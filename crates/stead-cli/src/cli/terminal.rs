//! `stead terminal …`: the commands on Terminals.
//!
//! With `--json`, `list` prints an array of the Terminals' records in their wire shape, `open`
//! prints `{ terminal_id, thread_id }`, `close` prints `{ terminal_id, closed }` and `restart`
//! prints `{ terminal_id, restarted }`.

use std::io::{self, IsTerminal, Write};

use clap::Subcommand;
use clap::builder::NonEmptyStringValueParser;
use serde::Deserialize;
use serde_json::{Value, json};
use stead_protocol::layout::SplitDirection;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::terminal::{
    ForegroundProgram, NewTabPosition, TERMINAL_RECORD_KIND, TerminalId, TerminalOnExit,
    TerminalOpen, TerminalOpenPlacement,
};
use stead_protocol::thread_log::ThreadId;

use super::link::{Failure, Link, report_outcome, unexpected_response, write_json, write_line};
use super::thread::{THREAD_VARIABLE, Target, absolute, confirm};
use super::{Cli, ExitStatus};
use crate::text::one_line;

/// The verbs on Terminals.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum TerminalCommand {
    /// List the Terminals of `$STEAD_THREAD`, or every Terminal outside a Thread.
    List {
        /// Only this Thread's Terminals (defaults to `$STEAD_THREAD`).
        #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        thread: Option<String>,
        /// Only this Project's Terminals, in every one of its Threads.
        #[arg(
            long,
            value_name = "ID",
            conflicts_with = "thread",
            value_parser = NonEmptyStringValueParser::new()
        )]
        project: Option<String>,
    },
    /// Open a Terminal that runs a command, in a new Tab unless told otherwise, and print its id.
    Open {
        /// The Thread to open it in.
        #[command(flatten)]
        target: Target,
        /// Where among the Thread's Tabs and Panes it goes.
        #[command(flatten)]
        placement: Placement,
        /// The directory it starts in (defaults to the Thread's).
        #[arg(long, value_name = "DIR", value_parser = NonEmptyStringValueParser::new())]
        cwd: Option<String>,
        /// Close the Terminal when the command exits, instead of keeping it to show how it ended.
        #[arg(long)]
        close_on_exit: bool,
        /// The command, after `--`. One argument is a shell command line. Several are a program
        /// and its arguments, each passed to it as written.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Close a Terminal, ending the program in it.
    Close {
        /// The Terminal id (from `stead terminal list`).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        id: String,
        /// Close it without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Run an ended Terminal's command again.
    Restart {
        /// The Terminal id (from `stead terminal list`).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        id: String,
    },
}

/// Where `open` puts a Terminal. A new terminal Tab, unless one of these says otherwise.
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct Placement {
    /// In a new terminal Tab (the default).
    #[arg(long, group = "placement")]
    tab: bool,
    /// In a Pane split off the one that shows this Terminal.
    #[arg(
        long,
        value_name = "ID",
        group = "placement",
        value_parser = NonEmptyStringValueParser::new()
    )]
    split_of: Option<String>,
    /// With `--split-of`, to its right (the default).
    #[arg(long, requires = "split_of", conflicts_with_all = ["tab", "pane", "below"])]
    beside: bool,
    /// With `--split-of`, underneath it.
    #[arg(long, requires = "split_of", conflicts_with_all = ["tab", "pane"])]
    below: bool,
    /// In the conversation Tab's terminal Pane.
    #[arg(long, group = "placement")]
    pane: bool,
}

impl Placement {
    fn wire(&self) -> TerminalOpenPlacement {
        if self.pane {
            return TerminalOpenPlacement::ConversationPane;
        }
        match &self.split_of {
            Some(id) => TerminalOpenPlacement::Split {
                terminal_id: TerminalId::new(id.as_str()),
                direction: if self.below {
                    SplitDirection::Below
                } else {
                    SplitDirection::Beside
                },
            },
            None => TerminalOpenPlacement::NewTab {
                position: NewTabPosition::End,
            },
        }
    }
}

/// What `list` reads of a `terminal` record. It takes any kind and state that a newer Steady
/// may name, and keeps a record that it can't read out of no other's way.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Listed {
    project_id: Option<String>,
    thread_id: Option<String>,
    kind: String,
    state: Value,
    title: Option<String>,
    cwd: String,
    foreground_program: Option<ForegroundProgram>,
}

/// Runs `command` over a connected `link`.
pub(super) fn run(
    command: &TerminalCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match command {
        TerminalCommand::List { thread, project } => {
            list(cli, link, stdout, thread.as_deref(), project.as_deref())
        }
        TerminalCommand::Open {
            target,
            placement,
            cwd,
            close_on_exit,
            command,
        } => {
            let thread_id = ThreadId::new(target.thread.as_str());
            let open = TerminalOpen {
                thread_id: Some(thread_id.clone()),
                cwd: cwd.as_deref().map(absolute).transpose()?,
                command: Some(command_line(command)),
                on_exit: if *close_on_exit {
                    TerminalOnExit::Close
                } else {
                    TerminalOnExit::Keep
                },
                placement: Some(placement.wire()),
                ..TerminalOpen::default()
            };
            let body = RequestBody::TerminalOpen(Box::new(open));
            let ResponseBody::TerminalOpened { terminal_id } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            if cli.json {
                let opened = json!({ "terminal_id": terminal_id, "thread_id": thread_id });
                write_json(stdout, &opened)?;
            } else {
                // Also with `--quiet`, since the id is what a script came for.
                write_line(stdout, terminal_id.as_str())?;
            }
            Ok(ExitStatus::Ok)
        }
        TerminalCommand::Close { id, yes } => close(cli, link, stdout, id, *yes),
        TerminalCommand::Restart { id } => {
            let terminal_id = TerminalId::new(id.as_str());
            let body = RequestBody::TerminalRestart {
                terminal_id: terminal_id.clone(),
            };
            let ResponseBody::TerminalRestarted = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            let restarted = json!({ "terminal_id": terminal_id, "restarted": true });
            report_outcome(cli, stdout, &restarted, "restarted")?;
            Ok(ExitStatus::Ok)
        }
    }
}

fn close(
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
    id: &str,
    yes: bool,
) -> Result<ExitStatus, Failure> {
    let terminal_id = TerminalId::new(id);
    if !yes {
        if !io::stdin().is_terminal() {
            return Err(Failure::request(format!(
                "refusing to close Terminal `{id}` without --yes"
            )));
        }
        if !confirm(&format!("Close Terminal {}?", one_line(id)))? {
            let kept = json!({ "terminal_id": terminal_id, "closed": false });
            report_outcome(cli, stdout, &kept, "aborted")?;
            return Ok(ExitStatus::NegativeAnswer);
        }
    }
    let body = RequestBody::TerminalClose {
        terminal_id: terminal_id.clone(),
    };
    let ResponseBody::TerminalClosed = link.call(body, |_| {})? else {
        return Err(unexpected_response());
    };
    let closed = json!({ "terminal_id": terminal_id, "closed": true });
    report_outcome(cli, stdout, &closed, "closed")?;
    Ok(ExitStatus::Ok)
}

/// The command line that Steady's shell runs for `words`. One word is a command line already.
/// Several are a program and its arguments, quoted so that the shell passes each on as written.
fn command_line(words: &[String]) -> String {
    if let [line] = words {
        return line.clone();
    }
    let words = words.iter().enumerate();
    let quoted: Vec<String> = words.map(|(at, word)| shell_word(word, at == 0)).collect();
    quoted.join(" ")
}

/// `word` as one word that POSIX shells and fish read alike.
fn shell_word(word: &str, is_program: bool) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "_-./:,@+=".contains(c);
    // A shell takes `A=b` for an assignment where the program goes, and zsh expands a leading `=`.
    let is_special = word.starts_with('=') || (is_program && word.contains('='));
    if !word.is_empty() && !is_special && word.chars().all(is_plain) {
        return word.to_owned();
    }
    let mut quoted = String::from("'");
    for c in word.chars() {
        match c {
            // Both leave the quotes for these. Between them, fish would take a backslash to
            // escape what follows it.
            '\'' | '\\' => {
                quoted.push_str("'\\");
                quoted.push(c);
                quoted.push('\'');
            }
            c => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

fn list(
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
    thread: Option<&str>,
    project: Option<&str>,
) -> Result<ExitStatus, Failure> {
    // Not clap's `env`, which would make `--project` conflict with the variable.
    let own = std::env::var(THREAD_VARIABLE)
        .ok()
        .filter(|id| !id.is_empty());
    let thread = thread.or(own.as_deref().filter(|_| project.is_none()));
    let (_, records) = link.subscribe_environment_index()?;
    let terminals: Vec<(&str, &Value, Listed)> = records
        .of_kind(TERMINAL_RECORD_KIND)
        .map(|(id, record)| (id, record, Listed::deserialize(record).unwrap_or_default()))
        .filter(|(_, _, terminal)| {
            thread.is_none_or(|id| terminal.thread_id.as_deref() == Some(id))
                && project.is_none_or(|id| terminal.project_id.as_deref() == Some(id))
        })
        .collect();
    if cli.json {
        let records: Vec<&Value> = terminals.iter().map(|(_, record, _)| *record).collect();
        write_json(stdout, &records)?;
        return Ok(ExitStatus::Ok);
    }
    for (id, _, terminal) in &terminals {
        if cli.quiet {
            write_line(stdout, id)?;
        } else {
            write_line(stdout, &terminal_line(id, terminal))?;
        }
    }
    Ok(ExitStatus::Ok)
}

/// One Terminal as a line: id, Thread, kind, state, foreground program, directory and title.
fn terminal_line(id: &str, terminal: &Listed) -> String {
    let program = terminal.foreground_program.as_ref();
    let mut line = format!(
        "{}  {}  {}  {}  {}  {}",
        one_line(id),
        one_line(terminal.thread_id.as_deref().unwrap_or("-")),
        one_line(&terminal.kind),
        one_line(&state_name(&terminal.state)),
        one_line(program.map_or("-", |program| &program.name)),
        one_line(&terminal.cwd),
    );
    if let Some(title) = &terminal.title {
        line.push_str("  ");
        line.push_str(&one_line(title));
    }
    line
}

/// A `TerminalState` in words, such as `running`, `exited 1` or `holder lost`.
fn state_name(state: &Value) -> String {
    let reason = &state["reason"];
    let name = |value: &Value| {
        value["type"]
            .as_str()
            .unwrap_or("unknown")
            .replace('_', " ")
    };
    match reason["type"].as_str() {
        None => name(state),
        Some("exited") => format!("exited {}", reason["code"]),
        Some("signaled") => format!("signaled {}", reason["signal"]),
        Some(_) => name(reason),
    }
}
