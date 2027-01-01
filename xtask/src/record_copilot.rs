//! `cargo xtask record-harness [--bin <path>] copilot <scenario>`: runs a short real Copilot CLI
//! session and commits its scrubbed session files under
//! `crates/stead-harness/fixtures/copilot/<version>/session-state/`, which is the layout of a
//! Copilot home. A scenario replaces only the sessions it recorded before.
//!
//! - `session`: a Subagent, a resume and a fork. It spends real tokens, with the user's own
//!   login or, when `COPILOT_PROVIDER_BASE_URL` is set, with that model provider and
//!   `COPILOT_MODEL`.
//! - `queued-after-error`: a message queued while a call of the model fails for good.
//! - `cut-off-reply`: replies that the output limit cuts off, and one that is only reasoning.
//! - `subagent-stop-hook`: a `subagentStop` hook that blocks once.
//!
//! All but `session` need no login and spend nothing: a scripted model on localhost
//! (`scripted_model.rs`) answers Copilot, which runs offline with a throwaway `HOME` and
//! `COPILOT_HOME`. Each runs in a directory of its own name, which is how the reader's tests
//! and a later recording find its sessions.
//!
//! The `copilot` on `PATH` is recorded, unless `--bin <path>` names another executable. To
//! record a version that isn't installed:
//!
//! ```text
//! npm install --prefix /tmp/copilot @github/copilot@<version>
//! cargo xtask record-harness --bin /tmp/copilot/node_modules/.bin/copilot copilot <scenario>
//! ```

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::record::{SILENCE_LIMIT, environment, literals, pin_events};
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

const FIXTURES: &str = "crates/stead-harness/fixtures/copilot";

/// The Copilot login's model when no other provider is set. It only has to be cheap.
const MODEL: &str = "claude-haiku-4.5";

/// A Subagent, so that the recording has one, and then a second process that resumes the
/// session.
const PROMPTS: &[&str] = &[
    "Use the task tool to have one sub-agent read notes.txt and add up its numbers. Wait for it, \
     then reply with the sum only.",
    "Which three numbers were in the file? Answer from memory, in one short line.",
];

/// What a recording keeps of each session.
const SESSION_FILES: [&str; 2] = ["events.jsonl", "workspace.yaml"];

/// The scripted model's name, which the recordings carry.
const SCRIPTED: &str = "scripted";

struct Scenario {
    name: &'static str,
    /// What answers Copilot.
    model: Model,
    /// Runs Copilot and returns the sessions to commit, the one that shows the scenario first.
    run: fn(&mut Scratch) -> Result<Vec<String>, String>,
    /// What the first session's events hold when Copilot did what the scenario is for, and
    /// what to say when they don't.
    shows: (&'static str, &'static str),
}

enum Model {
    /// The user's login or own provider. The sessions say they ran in `/work`.
    Real,
    /// A `ScriptedModel`. The sessions say they ran in `/work/<scenario>`.
    Scripted,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "session",
        model: Model::Real,
        run: session,
        shows: (
            r#""type":"subagent.started""#,
            "the model used no sub-agent",
        ),
    },
    Scenario {
        name: "queued-after-error",
        model: Model::Scripted,
        run: queued_after_error,
        shows: (r#""delivery":"queued""#, "no message was queued"),
    },
    Scenario {
        name: "cut-off-reply",
        model: Model::Scripted,
        run: cut_off_reply,
        shows: (r#""finishReason":"length""#, "no reply was cut off"),
    },
    Scenario {
        name: "subagent-stop-hook",
        model: Model::Scripted,
        run: subagent_stop_hook,
        shows: (r#""decision":"block""#, "no hook blocked"),
    },
];

pub fn run(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let Some(scenario) = SCENARIOS.iter().find(|known| known.name == scenario) else {
        let known: Vec<&str> = SCENARIOS.iter().map(|known| known.name).collect();
        return Err(format!(
            "unknown scenario {scenario:?}; known: {}",
            known.join(", ")
        ));
    };
    let binary = bin.unwrap_or_else(|| Path::new("copilot"));
    let version = version(binary)?;
    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record(root, &scratch, &version, scenario, binary);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    recorded?;
    pin_events(
        root,
        "copilot_reader",
        "recorded_events_match",
        &format!("copilot/{version}"),
    )
}

/// The version `copilot --version` reports, such as `1.0.129`.
fn version(binary: &Path) -> Result<String, String> {
    let output = Process::new(binary)
        .arg("--version")
        .output()
        .map_err(|err| format!("{} --version: {err}", binary.display()))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .map(|word| word.trim_end_matches('.'))
        .find(|word| word.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{} --version printed {printed:?}", binary.display()))
}

/// The directories one recording works in.
struct Scratch {
    binary: PathBuf,
    work: PathBuf,
    /// `COPILOT_HOME`, so that the recording stays out of the user's own sessions.
    home: PathBuf,
    /// `HOME` when the recording needs no login, to keep the user's own setup off the wire.
    user_home: Option<PathBuf>,
    /// The scripted model's base URL, when it answers instead of a real one.
    scripted: Option<String>,
}

impl Scratch {
    fn copilot(&self) -> Process {
        let mut command = Process::new(&self.binary);
        if let Some(url) = &self.scripted {
            // Nothing of the user's own setup: no login, provider, proxy or settings.
            command.env_clear();
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
            command
                .env("COPILOT_OFFLINE", "true")
                .env("COPILOT_PROVIDER_BASE_URL", url)
                .env("COPILOT_MODEL", SCRIPTED);
        }
        command
            .current_dir(&self.work)
            .env("COPILOT_HOME", &self.home)
            // Grants every tool.
            .env_remove("COPILOT_ALLOW_ALL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(user_home) = &self.user_home {
            command.env("HOME", user_home);
        }
        command
    }
}

fn record(
    root: &Path,
    scratch: &Path,
    version: &str,
    scenario: &Scenario,
    binary: &Path,
) -> Result<(), String> {
    let io = |err: std::io::Error| format!("{}: {err}", scratch.display());
    for dir in ["work", "copilot", "user"] {
        std::fs::create_dir_all(scratch.join(dir)).map_err(io)?;
    }
    // Copilot reports the resolved path, which differs where the temporary directory is a link.
    let scratch = scratch.canonicalize().map_err(io)?;
    let mut dirs = Scratch {
        binary: binary.to_owned(),
        work: scratch.join("work"),
        // Not `home`: the scrubber takes what follows `/home/` for a user's name.
        home: scratch.join("copilot"),
        user_home: None,
        scripted: None,
    };
    // Where the scrubbed sessions say they ran, which is what tells a scenario's from another's.
    let mut cwd = "/work".to_owned();
    let real_provider = match scenario.model {
        Model::Real => std::env::var("COPILOT_PROVIDER_BASE_URL").ok(),
        Model::Scripted => {
            dirs.work = dirs.work.join(scenario.name);
            std::fs::create_dir_all(&dirs.work).map_err(io)?;
            cwd = format!("/work/{}", scenario.name);
            None
        }
    };
    if real_provider.is_some() || matches!(scenario.model, Model::Scripted) {
        dirs.user_home = Some(scratch.join("user"));
    }

    let sessions = (scenario.run)(&mut dirs)?;
    let provider = dirs.scripted.clone().or(real_provider);

    let mut files = Vec::new();
    for id in &sessions {
        for file in SESSION_FILES {
            let path = dirs.home.join("session-state").join(id).join(file);
            let text = std::fs::read_to_string(&path)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            files.push((format!("{id}/{file}"), text));
        }
    }
    let (marker, missing) = scenario.shows;
    if !files[0].1.contains(marker) {
        return Err(format!("{missing}; record again"));
    }

    let mut private = literals(
        &scratch.join("work"),
        std::env::home_dir().as_deref(),
        None,
        environment(),
    );
    let mut add = |text: &str, placeholder: &str, is_path: bool| {
        private.push(Literal {
            private: text.to_owned(),
            placeholder: placeholder.to_owned(),
            is_path,
        });
    };
    for (path, placeholder) in [
        (&dirs.home, "/home/user/.copilot"),
        (&scratch.join("user"), "/home/user"),
    ] {
        add(&path.to_string_lossy(), placeholder, true);
    }
    if let Some(url) = provider.as_deref().filter(|url| !url.is_empty()) {
        add(url, "https://api.example.com", false);
        let host = url.split_once("://").map_or(url, |(_, rest)| rest);
        let host = host.split(['/', ':']).next().unwrap_or(host);
        add(host, "api.example.com", false);
    }
    write_sessions(&root.join(FIXTURES).join(version), &cwd, &files, &private)
}

/// Puts the new sessions in the version's home, in place of those that ran in `cwd` before.
/// Every other session keeps its files.
fn write_sessions(
    dir: &Path,
    cwd: &str,
    files: &[(String, String)],
    private: &[Literal],
) -> Result<(), String> {
    let io = |path: &Path, err: std::io::Error| format!("{}: {err}", path.display());
    let sessions = dir.join("session-state");
    let mut kept = Vec::new();
    let mut replaced = Vec::new();
    let entries = match std::fs::read_dir(&sessions) {
        Ok(entries) => entries.collect::<Result<Vec<_>, _>>(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
    .map_err(|err| io(&sessions, err))?;
    for entry in entries {
        let session = entry.path();
        let mut own = false;
        let mut theirs = Vec::new();
        for file in SESSION_FILES {
            let path = session.join(file);
            let text = std::fs::read_to_string(&path).map_err(|err| io(&path, err))?;
            own |= file == "workspace.yaml"
                && text
                    .lines()
                    .any(|line| line.strip_prefix("cwd:").map(str::trim) == Some(cwd));
            let name = format!("{}/{file}", entry.file_name().to_string_lossy());
            theirs.push((name, text));
        }
        if own {
            replaced.push(session);
        } else {
            kept.extend(theirs);
        }
    }
    // Scrubbed first, so that a failure leaves the old recording.
    let scrubbed = scrub::copilot_files(files, &kept, private)?;
    for session in replaced {
        std::fs::remove_dir_all(&session).map_err(|err| io(&session, err))?;
    }
    for (name, text) in scrubbed {
        let path = sessions.join(name);
        std::fs::create_dir_all(path.parent().expect("a file in a session"))
            .map_err(|err| io(&path, err))?;
        std::fs::write(&path, text).map_err(|err| io(&path, err))?;
        println!("Wrote {}", path.display());
    }
    Ok(())
}

/// A run with a real model, then a resume and a fork. Returns both sessions.
fn session(dirs: &mut Scratch) -> Result<Vec<String>, String> {
    let notes = dirs.work.join("notes.txt");
    std::fs::write(&notes, "12\n7\n30\n").map_err(|err| format!("{}: {err}", notes.display()))?;
    let session = Uuid::new_v4().to_string();
    for (number, prompt) in PROMPTS.iter().enumerate() {
        let flag = if number == 0 {
            "--session-id"
        } else {
            "--resume"
        };
        let mut args = Vec::new();
        if std::env::var_os("COPILOT_MODEL").is_none() {
            args.extend(["--model", MODEL]);
        }
        prompt_once(dirs, &format!("{flag}={session}"), prompt, &args)?;
    }
    let fork = fork(dirs, &session)?;
    Ok(vec![session, fork])
}

fn start_model(dirs: &mut Scratch, replies: Vec<Reply>) -> Result<ScriptedModel, String> {
    let model = ScriptedModel::start(replies).map_err(|err| format!("scripted model: {err}"))?;
    dirs.scripted = Some(model.url.clone());
    Ok(model)
}

/// Queues a message while the model holds the call that it is about to refuse. `copilot -p`
/// takes one prompt, so this drives the JSON-RPC server.
fn queued_after_error(dirs: &mut Scratch) -> Result<Vec<String>, String> {
    let (release, held): (Sender<()>, Receiver<()>) = channel();
    let model = start_model(
        dirs,
        vec![
            Reply::refusal(400, None, "The scripted model refused the request.").held(held),
            Reply::text("Goodbye."),
        ],
    )?;
    let session = Uuid::new_v4().to_string();
    let mut server = Server::start(dirs)?;
    // The server takes its provider with the session, not from the environment.
    server.call(
        "session.create",
        json!({
            "sessionId": session,
            "model": format!("stead/{SCRIPTED}"),
            "inference": {
                "providers": [{"name": "stead", "type": "openai", "baseUrl": model.url}],
                "models": [{"id": SCRIPTED, "provider": "stead"}],
            },
            "availableTools": ["view"],
        }),
    )?;
    server.call(
        "session.send",
        json!({"sessionId": session, "prompt": "Say hello."}),
    )?;
    server.call(
        "session.send",
        json!({"sessionId": session, "prompt": "Say goodbye instead.", "mode": "enqueue"}),
    )?;
    release
        .send(())
        .map_err(|_| "Copilot didn't call the model".to_owned())?;
    server.wait_for_event("session.idle")?;
    // Writes the session's shutdown.
    server.call("session.destroy", json!({"sessionId": session}))?;
    drop(server);
    model.finish()?;
    Ok(vec![session])
}

/// One Turn in which the output limit cuts off reasoning and then a reply, and one whose reply
/// is only reasoning.
fn cut_off_reply(dirs: &mut Scratch) -> Result<Vec<String>, String> {
    let model = start_model(
        dirs,
        vec![
            Reply::reasoning("Counting takes some thought.").cut_off(),
            Reply::text("One, two, three,").cut_off(),
            Reply::text("four, five, six."),
            Reply::reasoning("There is nothing to say."),
        ],
    )?;
    let session = Uuid::new_v4().to_string();
    let flag = format!("--session-id={session}");
    prompt_once(dirs, &flag, "Count to six.", &["--stream", "off"])?;
    let flag = format!("--resume={session}");
    prompt_once(dirs, &flag, "Say nothing.", &["--stream", "off"])?;
    model.finish()?;
    Ok(vec![session])
}

/// A Subagent whose first stop a hook blocks.
fn subagent_stop_hook(dirs: &mut Scratch) -> Result<Vec<String>, String> {
    let task = json!({
        "description": "Add two numbers",
        "prompt": "Add 12 and 7.",
        "agent_type": "general-purpose",
        "name": "adder",
        "mode": "sync",
    });
    let model = start_model(
        dirs,
        vec![
            Reply::tool_call("task", task),
            Reply::text("The sum is 19."),
            Reply::text("The larger number is 12."),
            Reply::text("19"),
        ],
    )?;
    // Blocks while there is no `blocked` file, so only once.
    let script = concat!(
        "cat > /dev/null; if [ ! -e blocked ]; then : > blocked; ",
        r#"echo '{"decision":"block","reason":"Also name the larger number."}'; fi"#,
    );
    let hooks = json!({
        "version": 1,
        "hooks": {"subagentStop": [{"type": "command", "bash": script}]},
    });
    let dir = dirs.home.join("hooks");
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join("stead.json"), hooks.to_string()))
        .map_err(|err| format!("{}: {err}", dir.display()))?;
    let session = Uuid::new_v4().to_string();
    let flag = format!("--session-id={session}");
    let prompt = "Have a sub-agent add 12 and 7.";
    prompt_once(dirs, &flag, prompt, &["--stream", "off"])?;
    model.finish()?;
    Ok(vec![session])
}

/// Sends one prompt to a new Copilot process and waits for it to finish.
fn prompt_once(dirs: &Scratch, session: &str, prompt: &str, args: &[&str]) -> Result<(), String> {
    let mut command = dirs.copilot();
    command.args(["-p", prompt, session, "--silent"]).args(args);
    command.args([
        "--no-custom-instructions",
        "--disable-builtin-mcps",
        "--no-auto-update",
        "--available-tools",
        "view,task,read_agent",
        "--allow-tool",
        "view",
    ]);
    let mut child = command.spawn().map_err(|err| format!("copilot: {err}"))?;
    // Read on the side, so that a long reply can't block Copilot.
    let mut output = child.stdout.take().expect("stdout is piped");
    let reader = std::thread::spawn(move || {
        let mut reply = String::new();
        output.read_to_string(&mut reply).map(|_| reply)
    });
    let status = wait(&mut child)?;
    let reply = reader
        .join()
        .expect("reading doesn't panic")
        .map_err(|err| format!("reading from copilot: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("copilot exited with {status}: {reply}"))
    }
}

fn wait(child: &mut Child) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + SILENCE_LIMIT;
    loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            return Ok(status);
        }
        if Instant::now() > deadline {
            stop(child);
            return Err(format!("copilot ran for more than {SILENCE_LIMIT:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stop(child: &mut Child) {
    // Best effort: it may have exited already.
    let _ = child.kill();
    let _ = child.wait();
}

/// Forks `session` through Copilot's JSON-RPC server, which `copilot -p` can't do, and returns
/// the new session's id.
fn fork(dirs: &Scratch, session: &str) -> Result<String, String> {
    let result = Server::start(dirs)?.call("sessions.fork", json!({"sessionId": session}))?;
    result["sessionId"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("copilot couldn't fork the session: {result}"))
}

/// Copilot's JSON-RPC server, stopped when dropped.
struct Server {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<std::io::Result<Value>>,
    requests: u64,
}

impl Server {
    fn start(dirs: &Scratch) -> Result<Self, String> {
        let mut command = dirs.copilot();
        command
            .args(["--headless", "--stdio", "--no-auto-update"])
            .stdin(Stdio::piped());
        let mut child = command.spawn().map_err(|err| format!("copilot: {err}"))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let output = child.stdout.take().expect("stdout is piped");
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let message = read_message(&mut output);
                let ended = message.is_err();
                if sender.send(message).is_err() || ended {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            messages,
            requests: 0,
        })
    }

    /// The result of one request. Notifications that come before the answer are dropped.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.requests += 1;
        let id = self.requests;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let request = request.to_string();
        write!(
            self.stdin,
            "Content-Length: {}\r\n\r\n{request}",
            request.len()
        )
        .and_then(|()| self.stdin.flush())
        .map_err(|err| format!("writing to copilot: {err}"))?;
        let mut answer = self.receive(method, |message| message["id"] == id)?;
        match answer.get_mut("result") {
            Some(result) => Ok(result.take()),
            None => Err(format!("copilot refused {method}: {answer}")),
        }
    }

    /// Waits for a session event of `kind`.
    fn wait_for_event(&mut self, kind: &str) -> Result<(), String> {
        self.receive(kind, |message| {
            message["method"] == "session.event" && message["params"]["event"]["type"] == kind
        })
        .map(drop)
    }

    fn receive(&mut self, awaited: &str, wanted: impl Fn(&Value) -> bool) -> Result<Value, String> {
        loop {
            match self.messages.recv_timeout(SILENCE_LIMIT) {
                Ok(Ok(message)) if wanted(&message) => return Ok(message),
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(format!("reading from copilot: {err}")),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    return Err(format!("copilot didn't answer with {awaited}"));
                }
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        stop(&mut self.child);
    }
}

/// One `Content-Length` framed JSON-RPC message.
fn read_message(output: &mut impl BufRead) -> std::io::Result<Value> {
    let mut length = 0;
    loop {
        let mut header = String::new();
        if output.read_line(&mut header)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if header.trim().is_empty() {
            break;
        }
        if let Some(value) = header.trim().strip_prefix("Content-Length:") {
            length = value.trim().parse().map_err(std::io::Error::other)?;
        }
    }
    let mut body = vec![0; length];
    output.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(std::io::Error::other)
}
