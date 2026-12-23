//! `cargo xtask record-harness copilot session`: runs one short real Copilot CLI session, forks
//! it, and commits the scrubbed session files under
//! `crates/stead-harness/fixtures/copilot/<version>/session-state/`, which is the layout of a
//! Copilot home.
//!
//! Recording spends real tokens, with the user's own login or, when
//! `COPILOT_PROVIDER_BASE_URL` is set, with that model provider and `COPILOT_MODEL`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::record::{SILENCE_LIMIT, literals};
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

pub fn run(root: &Path, scenario: &str) -> Result<(), String> {
    if scenario != "session" {
        return Err(format!("unknown scenario {scenario:?}; known: session"));
    }
    let version = version()?;
    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record(root, &scratch, &version);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    recorded?;
    pin_events(root, &version)
}

/// The version `copilot --version` reports, such as `1.0.129`.
fn version() -> Result<String, String> {
    let output = Process::new("copilot")
        .arg("--version")
        .output()
        .map_err(|err| format!("copilot --version: {err}"))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .map(|word| word.trim_end_matches('.'))
        .find(|word| word.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("copilot --version printed {printed:?}"))
}

/// The directories one recording works in.
struct Scratch {
    work: PathBuf,
    /// `COPILOT_HOME`, so that the recording stays out of the user's own sessions.
    home: PathBuf,
    /// `HOME` when the recording needs no login, to keep the user's own setup off the wire.
    user: Option<PathBuf>,
}

impl Scratch {
    fn copilot(&self) -> Process {
        let mut command = Process::new("copilot");
        command
            .current_dir(&self.work)
            .env("COPILOT_HOME", &self.home)
            // Grants every tool.
            .env_remove("COPILOT_ALLOW_ALL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(user) = &self.user {
            command.env("HOME", user);
        }
        command
    }
}

fn record(root: &Path, scratch: &Path, version: &str) -> Result<(), String> {
    let io = |err: std::io::Error| format!("{}: {err}", scratch.display());
    for dir in ["work", "home", "user"] {
        std::fs::create_dir_all(scratch.join(dir)).map_err(io)?;
    }
    // Copilot reports the resolved path, which differs where the temporary directory is a link.
    let scratch = scratch.canonicalize().map_err(io)?;
    let provider = std::env::var("COPILOT_PROVIDER_BASE_URL").ok();
    let dirs = Scratch {
        work: scratch.join("work"),
        home: scratch.join("home"),
        user: provider.as_ref().map(|_| scratch.join("user")),
    };
    std::fs::write(dirs.work.join("notes.txt"), "12\n7\n30\n").map_err(io)?;

    let session = Uuid::new_v4().to_string();
    for (number, prompt) in PROMPTS.iter().enumerate() {
        let flag = if number == 0 {
            "--session-id"
        } else {
            "--resume"
        };
        prompt_once(&dirs, &format!("{flag}={session}"), prompt)?;
    }
    let fork = fork(&dirs, &session)?;

    let mut files = Vec::new();
    for id in [&session, &fork] {
        for name in ["events.jsonl", "workspace.yaml"] {
            let path = dirs.home.join("session-state").join(id).join(name);
            let text = std::fs::read_to_string(&path)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            files.push((format!("{id}/{name}"), text));
        }
    }
    if !files[0].1.contains(r#""type":"subagent.started""#) {
        return Err("the model used no sub-agent; record again".to_owned());
    }

    let environment = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    let mut private = literals(
        &dirs.work,
        std::env::home_dir().as_deref(),
        None,
        environment,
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
    let scrubbed = scrub::copilot_files(&files, &private)?;

    let dir = root.join(FIXTURES).join(version);
    // A recording replaces the version's sessions, whose ids are new each time.
    match std::fs::remove_dir_all(&dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{}: {err}", dir.display()));
        }
        _ => {}
    }
    for (name, text) in scrubbed {
        let path = dir.join("session-state").join(name);
        let io = |err: std::io::Error| format!("{}: {err}", path.display());
        std::fs::create_dir_all(path.parent().expect("a file in a session")).map_err(io)?;
        std::fs::write(&path, text).map_err(io)?;
        println!("Wrote {}", path.display());
    }
    Ok(())
}

/// Sends one prompt to a new Copilot process and waits for it to finish.
fn prompt_once(dirs: &Scratch, session: &str, prompt: &str) -> Result<(), String> {
    let mut command = dirs.copilot();
    command.args(["-p", prompt, session, "--silent"]);
    if std::env::var_os("COPILOT_MODEL").is_none() {
        command.args(["--model", MODEL]);
    }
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
    let mut command = dirs.copilot();
    command
        .args(["--headless", "--stdio", "--no-auto-update"])
        .stdin(Stdio::piped());
    let mut child = command.spawn().map_err(|err| format!("copilot: {err}"))?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "sessions.fork",
        "params": {"sessionId": session},
    })
    .to_string();
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let sent = write!(stdin, "Content-Length: {}\r\n\r\n{request}", request.len())
        .and_then(|()| stdin.flush());
    let output = child.stdout.take().expect("stdout is piped");
    let (sender, response) = channel();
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
    let answer = loop {
        match response.recv_timeout(SILENCE_LIMIT) {
            Ok(Ok(message)) if message["id"] == 1 => break Ok(message),
            Ok(Ok(_)) => {}
            Ok(Err(err)) => break Err(format!("reading from copilot: {err}")),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                break Err("copilot didn't answer the fork request".to_owned());
            }
        }
    };
    stop(&mut child);
    sent.map_err(|err| format!("writing to copilot: {err}"))?;
    let answer = answer?;
    answer["result"]["sessionId"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("copilot couldn't fork the session: {answer}"))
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

/// Writes the Harness events of the new sessions beside them, through the reader test.
fn pin_events(root: &Path, version: &str) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let status = Process::new(cargo)
        .args([
            "test",
            "--locked",
            "-p",
            "stead-harness",
            "--test",
            "copilot_reader",
        ])
        .args(["--", "--exact", "recorded_events_match"])
        .env("UPDATE_HARNESS_EVENTS", format!("copilot/{version}"))
        .current_dir(root)
        .status()
        .map_err(|err| format!("cargo test: {err}"))?;
    if !status.success() {
        return Err(format!("reading the recording of {version} failed"));
    }
    println!("Review the diff of the sessions and their events before committing.");
    Ok(())
}
