//! Records one Codex session and keeps the session files it wrote.
//!
//! `codex app-server` runs in a Codex home and a user directory of its own, with a cleared
//! environment, so that nothing set up on this machine is recorded. It signs in with the
//! `auth.json` of the user's Codex home, or with `OPENAI_API_KEY`. `CODEX_RECORD_CONFIG`
//! names a `config.toml` to use instead of the default one, for another model or provider.
//!
//! The model runs without a sandbox, which not every machine has, so Codex asks before it runs
//! a command. Only the commands that the scenario lists are allowed, and every other request is
//! declined.
//!
//! The fixture is `codex/<version>/<scenario>/`, which holds what the Codex home would:
//! `session_index.jsonl` and the rollouts under `sessions/YYYY/MM/DD/`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::record::{SILENCE_LIMIT, environment, literals, pin_events};
use crate::scrub::{self, Literal};

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static str)],
    /// The first Turn of the session.
    prompt: &'static str,
    /// The name the session is given.
    title: &'static str,
    /// A Turn of a fork made after the first Turn.
    fork_prompt: &'static str,
    /// The commands the model may run, as the shell gets them.
    allowed: &'static [&'static str],
}

const SCENARIOS: &[Scenario] = &[
    // Reasoning, a command, a Subagent, a reply, a title and a fork.
    Scenario {
        name: "session",
        files: &[("notes.txt", "12\n7\n30\n")],
        prompt: "First run the command `cat notes.txt`. Then spawn exactly one subagent, put the \
                 three numbers in its task, ask it which way of adding, subtracting and \
                 multiplying them gets closest to 100, and wait for it. Answer in one short \
                 sentence.",
        title: "Get close to 100",
        fork_prompt: "Reply with the single word: ok",
        allowed: &["cat notes.txt"],
    },
];

const CONFIG_VARIABLE: &str = "CODEX_RECORD_CONFIG";

const DEFAULT_CONFIG: &str = r#"model = "gpt-6-luna"
model_reasoning_effort = "medium"
model_reasoning_summary = "detailed"
"#;

/// What Codex needs of this machine's environment. The variable that a provider's `env_key`
/// names is added to these.
const KEPT_VARIABLES: &[&str] = &["LANG", "OPENAI_API_KEY", "PATH", "TERM", "TMPDIR"];

pub fn run(root: &Path, scenario: &str) -> Result<(), String> {
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = SCENARIOS.iter().map(|known| known.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    let version = codex_version()?;
    let config = match std::env::var_os(CONFIG_VARIABLE) {
        Some(path) => {
            std::fs::read_to_string(&path).map_err(|err| format!("{CONFIG_VARIABLE}: {err}"))?
        }
        None => DEFAULT_CONFIG.to_owned(),
    };

    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record(scenario, &scratch, &config);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);

    let dir = root
        .join("crates/stead-harness/fixtures/codex")
        .join(&version);
    let home = dir.join(scenario.name);
    let io = |err: std::io::Error| format!("{}: {err}", home.display());
    let recorded = recorded?;
    match std::fs::remove_dir_all(&home) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(io(err)),
        _ => {}
    }
    for (name, text) in recorded {
        let path = home.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        std::fs::write(&path, text).map_err(io)?;
    }
    println!("Wrote {}", home.display());
    pin_events(
        root,
        "codex_reader",
        "recorded_events_match",
        &format!("{version}/{}", scenario.name),
    )
}

/// The version `codex --version` reports, such as `0.180.0`.
fn codex_version() -> Result<String, String> {
    let output = Process::new("codex")
        .arg("--version")
        .output()
        .map_err(|err| format!("codex --version: {err}"))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .next_back()
        .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("codex --version printed {printed:?}"))
}

/// The session files of a Codex home, as their path inside it and their text: the session
/// index, then the rollouts in the order of their names.
pub fn files(home: &Path) -> Result<Vec<(String, String)>, String> {
    let mut paths = Vec::new();
    let mut dirs = vec![home.join("sessions")];
    while let Some(dir) = dirs.pop() {
        let io = |err: std::io::Error| format!("{}: {err}", dir.display());
        for entry in std::fs::read_dir(&dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths.insert(0, home.join("session_index.jsonl"));
    paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            let name = path.strip_prefix(home).ok().and_then(Path::to_str);
            let name = name.ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
            Ok((name.to_owned(), text))
        })
        .collect()
}

/// Runs the scenario and returns the scrubbed session files.
fn record(
    scenario: &Scenario,
    scratch: &Path,
    config: &str,
) -> Result<Vec<(String, String)>, String> {
    let io = |err: std::io::Error| format!("{}: {err}", scratch.display());
    std::fs::create_dir_all(scratch).map_err(io)?;
    // Codex reports resolved paths, which differ where the temporary directory is a link.
    let scratch = scratch.canonicalize().map_err(io)?;
    let work = scratch.join("work");
    let home = scratch.join("codex-home");
    // Not called `home`, which the scrubber would take for the parent of a user's name.
    let user = scratch.join("codex-user");
    for dir in [&work, &home, &user] {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    for (name, contents) in scenario.files {
        std::fs::write(work.join(name), contents).map_err(io)?;
    }
    std::fs::write(home.join("config.toml"), config).map_err(io)?;
    if let Some(auth) = users_auth().filter(|auth| auth.exists()) {
        // A link, so that a login Codex refreshes is not lost with the scratch directory.
        std::os::unix::fs::symlink(auth, home.join("auth.json")).map_err(io)?;
    }

    let mut server = Server::start(&work, &home, &user, config, scenario.allowed)?;
    drive(&mut server, scenario, &work)?;
    server.finish()?;

    let files = files(&home)?;
    if !files
        .iter()
        .any(|(_, text)| text.contains("\"parent_thread_id\""))
    {
        return Err("the model started no Subagent; record again".to_owned());
    }
    scrub::codex_files(&files, &recording_literals(&work, &home, &user)?)
}

fn users_auth() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
        .map(|home| home.join("auth.json"))
}

fn recording_literals(work: &Path, home: &Path, user: &Path) -> Result<Vec<Literal>, String> {
    let mut found = literals(work, Some(user), None, environment());
    // The Codex home stands where Claude's configuration directory would.
    for literal in literals(work, None, Some(home), []) {
        if literal.placeholder.ends_with(".claude") || literal.placeholder.ends_with("-claude") {
            let placeholder = literal.placeholder.replace("claude", "codex");
            found.push(Literal {
                placeholder,
                ..literal
            });
        }
    }
    for (name, value) in environment() {
        if name.ends_with("_BASE_URL") && !value.is_empty() {
            found.push(Literal {
                private: value,
                placeholder: "https://api.example.com".to_owned(),
                is_path: false,
            });
        }
    }
    Ok(found)
}

fn drive(server: &mut Server, scenario: &Scenario, work: &Path) -> Result<(), String> {
    let client =
        json!({"name": "stead-record", "title": "stead record-harness", "version": "0.0.0"});
    server.call("initialize", json!({"clientInfo": client}))?;
    server.send(&json!({"method": "initialized"}))?;
    let started = server.call(
        "thread/start",
        json!({"cwd": work, "approvalPolicy": "untrusted", "sandbox": "danger-full-access"}),
    )?;
    let session = thread_id(&started)?;
    server.turn(&session, scenario.prompt)?;
    server.call(
        "thread/name/set",
        json!({"threadId": session, "name": scenario.title}),
    )?;
    let fork = server.call("thread/fork", json!({"threadId": session}))?;
    server.turn(&thread_id(&fork)?, scenario.fork_prompt)
}

fn thread_id(response: &Value) -> Result<String, String> {
    response["thread"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "codex answered with no thread id".to_owned())
}

/// One running `codex app-server`.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    requests: u64,
    /// The commands an approval request may run, as Codex writes them.
    allowed: Vec<String>,
}

impl Server {
    fn start(
        work: &Path,
        home: &Path,
        user: &Path,
        config: &str,
        allowed: &[&str],
    ) -> Result<Self, String> {
        let provider_keys: Vec<&str> = config
            .lines()
            .filter_map(|line| line.trim().strip_prefix("env_key"))
            .filter_map(|rest| rest.split('"').nth(1))
            .collect();
        let kept = environment().filter(|(name, _)| {
            KEPT_VARIABLES.contains(&name.as_str()) || provider_keys.contains(&name.as_str())
        });
        let mut child = Process::new("codex")
            .arg("app-server")
            .current_dir(work)
            .env_clear()
            .envs(kept)
            .env("HOME", user)
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| format!("codex app-server: {err}"))?;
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
        Ok(Self {
            child,
            stdin,
            stdout,
            requests: 0,
            // Codex names the user's shell and quotes the script it runs.
            allowed: allowed
                .iter()
                .flat_map(|command| {
                    ["/bin/bash", "/usr/bin/bash", "/bin/zsh", "/bin/sh"]
                        .map(|shell| format!("{shell} -lc '{command}'"))
                })
                .collect(),
        })
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().expect("open until the server ends");
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .map_err(|err| format!("writing to codex: {err}"))
    }

    /// The next message from Codex, or `None` at the end of its output. A request Codex makes
    /// is answered here.
    fn receive(&mut self) -> Result<Option<Value>, String> {
        loop {
            let line = match self.stdout.recv_timeout(SILENCE_LIMIT) {
                Ok(line) => line.map_err(|err| format!("reading from codex: {err}"))?,
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("codex was silent for {SILENCE_LIMIT:?}"));
                }
            };
            let message: Value =
                serde_json::from_str(&line).map_err(|err| format!("from codex: {err}"))?;
            if message["method"].is_string() && !message["id"].is_null() {
                let allowed = message["method"] == "item/commandExecution/requestApproval"
                    && message["params"]["command"]
                        .as_str()
                        .is_some_and(|command| self.allowed.iter().any(|known| known == command));
                let decision = if allowed { "accept" } else { "decline" };
                let id = &message["id"];
                self.send(&json!({"id": id, "result": {"decision": decision}}))?;
                continue;
            }
            return Ok(Some(message));
        }
    }

    /// Reads until a message that `wanted` accepts.
    fn wait_for(&mut self, wanted: impl Fn(&Value) -> bool) -> Result<Value, String> {
        loop {
            let message = self.receive()?.ok_or("codex's output ended early")?;
            if wanted(&message) {
                return Ok(message);
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.requests += 1;
        let id = self.requests;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        let answer = self.wait_for(|message| message["id"] == id && message["method"].is_null())?;
        match &answer["error"] {
            Value::Null => Ok(answer["result"].clone()),
            error => Err(format!("{method}: {error}")),
        }
    }

    /// Sends one prompt and reads until its Turn completes.
    fn turn(&mut self, thread: &str, prompt: &str) -> Result<(), String> {
        let input = json!([{"type": "text", "text": prompt}]);
        self.call("turn/start", json!({"threadId": thread, "input": input}))?;
        let done = self.wait_for(|message| {
            message["method"] == "turn/completed" && message["params"]["threadId"] == thread
        })?;
        match done["params"]["turn"]["status"].as_str() {
            Some("completed") => Ok(()),
            // An error from the API could name the account, so it isn't printed.
            status => Err(format!("the Turn ended {status:?}, not completed")),
        }
    }

    /// Closes stdin and waits for Codex to write what it still holds and exit.
    fn finish(mut self) -> Result<(), String> {
        self.stdin = None;
        while self.receive()?.is_some() {}
        let status = self.child.wait().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("codex exited with {status}"))
        }
    }
}

impl Drop for Server {
    /// Ends a Codex process left running by an abandoned recording.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
