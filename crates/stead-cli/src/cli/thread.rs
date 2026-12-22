//! `stead thread …`: the commands on Threads.
//!
//! With `--json`, `new` prints the Thread, `list` an array of Threads and `show` an array of
//! Thread log items, each in its wire shape. `show --follow` prints one item per line, and
//! a line again each time that item changes, so a reader keeps the last line per item id.

use std::io::Write;
use std::path::Path;

use clap::Subcommand;
use clap::builder::NonEmptyStringValueParser;
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{
    Entry, EntryBody, ItemId, Items, Patch, ThreadId, TurnOutcome, fold,
};

use super::output::{Transcript, outcome_name, thread_line};
use super::session::{Failure, Session};
use super::turn::TurnWatch;
use super::{Cli, ExitStatus};

/// The variable Steady sets in every Terminal and Harness it launches, to their Thread.
const THREAD_VARIABLE: &str = "STEAD_THREAD";

/// How many waiting events `show --follow` takes before it prints what they changed.
const FOLLOW_BATCH: usize = 1000;

/// The verbs on Threads.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum ThreadCommand {
    /// Create a Thread.
    New {
        /// The directory its agent works in (defaults to the current directory).
        #[arg(long, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
        cwd: Option<String>,
        /// The Thread's title.
        #[arg(long)]
        title: Option<String>,
    },
    /// List every Thread.
    List,
    /// Send a Thread's agent a message.
    Send {
        /// The message.
        text: String,
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Block until the message's Turn finishes, and exit 1 unless it completed.
        #[arg(long)]
        wait: bool,
    },
    /// Interrupt a Thread's running Turn.
    Interrupt {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Print a Thread's log.
    Show {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Keep printing as the log grows. With --json, an item's line repeats when it
        /// changes.
        #[arg(long)]
        follow: bool,
    },
}

/// Which Thread a command acts on.
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct Target {
    /// The Thread.
    #[arg(
        long,
        env = THREAD_VARIABLE,
        value_name = "ID",
        value_parser = NonEmptyStringValueParser::new()
    )]
    pub thread: String,
}

impl Target {
    fn id(&self) -> ThreadId {
        ThreadId::new(self.thread.as_str())
    }
}

/// Runs `command` over a connected `session`.
pub(super) fn run(
    command: &ThreadCommand,
    cli: &Cli,
    session: &mut Session<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let mut command_run = Run {
        cli,
        session,
        stdout,
    };
    match command {
        ThreadCommand::New { cwd, title } => command_run.new_thread(cwd.as_deref(), title.clone()),
        ThreadCommand::List => command_run.list(),
        ThreadCommand::Send { text, target, wait } => {
            command_run.send(target.id(), text.clone(), *wait)
        }
        ThreadCommand::Interrupt { target } => command_run.interrupt(target.id()),
        ThreadCommand::Show { target, follow } => command_run.show(target.id(), *follow),
    }
}

/// One command being run.
struct Run<'a, 'c, W> {
    cli: &'a Cli,
    session: &'a mut Session<'c>,
    stdout: &'a mut W,
}

impl<W: Write> Run<'_, '_, W> {
    fn new_thread(
        &mut self,
        cwd: Option<&str>,
        title: Option<String>,
    ) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadCreate {
            cwd: absolute(cwd.unwrap_or("."))?,
            title,
        };
        let ResponseBody::ThreadCreated { thread } = self.session.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            self.print_line(&to_json(&thread)?)?;
        } else if self.cli.quiet {
            self.print_line(thread.id.as_str())?;
        } else {
            self.print_line(&thread_line(&thread))?;
        }
        Ok(ExitStatus::Ok)
    }

    fn list(&mut self) -> Result<ExitStatus, Failure> {
        let response = self.session.call(RequestBody::ThreadList, |_| {})?;
        let ResponseBody::ThreadList { threads } = response else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            self.print_line(&to_json(&threads)?)?;
        } else {
            for thread in &threads {
                if self.cli.quiet {
                    self.print_line(thread.id.as_str())?;
                } else {
                    self.print_line(&thread_line(thread))?;
                }
            }
        }
        Ok(ExitStatus::Ok)
    }

    fn send(
        &mut self,
        thread_id: ThreadId,
        text: String,
        wait: bool,
    ) -> Result<ExitStatus, Failure> {
        // Subscribed before the message is sent, so that every entry after it arrives, in
        // order.
        let subscription = if wait {
            Some(self.subscribe(&thread_id)?)
        } else {
            None
        };
        let mut early = Vec::new();
        let body = RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text,
        };
        let response = self.session.call(body, |event| early.push(event))?;
        let ResponseBody::ThreadSent { item_id } = response else {
            return Err(unexpected_response());
        };
        if subscription.is_none() {
            let sent = json!({ "thread_id": thread_id, "item_id": item_id });
            self.report(&sent, "sent")?;
            return Ok(ExitStatus::Ok);
        }

        let mut watch = TurnWatch::new(item_id.clone());
        let mut early = early.into_iter();
        let (turn_id, outcome) = loop {
            let event = match early.next() {
                Some(event) => event,
                None => self.session.next_event()?,
            };
            match event {
                ClientEvent::ThreadLogEntry { entry, .. } => {
                    if let Some(ended) = watch.observe(&entry) {
                        break ended;
                    }
                }
                ClientEvent::ThreadLogSnapshot { .. } => {
                    return Err(Failure::request(
                        "Steady replaced the Thread log, so how the Turn ended is unknown",
                    ));
                }
                _ => {}
            }
        };
        let finished = json!({
            "thread_id": thread_id,
            "item_id": item_id,
            "turn_id": turn_id,
            "outcome": outcome,
        });
        let status = match outcome {
            TurnOutcome::Completed => ExitStatus::Ok,
            TurnOutcome::Failed | TurnOutcome::Interrupted { .. } => ExitStatus::NegativeAnswer,
        };
        match self.report(&finished, outcome_name(outcome)) {
            // A reader that has gone doesn't turn an incomplete Turn into success.
            Err(failure) if failure.status != ExitStatus::Ok => Err(failure),
            _ => Ok(status),
        }
    }

    fn interrupt(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadInterrupt {
            thread_id: thread_id.clone(),
        };
        let response = self.session.call(body, |_| {})?;
        let ResponseBody::ThreadInterruptRequested = response else {
            return Err(unexpected_response());
        };
        self.report(&json!({ "thread_id": thread_id }), "interrupt requested")?;
        Ok(ExitStatus::Ok)
    }

    fn show(&mut self, thread_id: ThreadId, follow: bool) -> Result<ExitStatus, Failure> {
        let (subscription, mut items) = self.subscribe(&thread_id)?;
        let mut transcript = Transcript::default();
        if !follow && self.cli.json {
            self.print_line(&to_json(&items)?)?;
            return Ok(ExitStatus::Ok);
        }
        let every_item: Vec<ItemId> = items
            .as_slice()
            .iter()
            .map(|item| item.id.clone())
            .collect();
        self.print_items(&items, &every_item, &mut transcript)?;
        if !follow {
            self.print(transcript.finish())?;
            return Ok(ExitStatus::Ok);
        }

        loop {
            let mut changed = Vec::new();
            let mut next = Some(self.session.next_event()?);
            let mut taken = 0;
            // Entries that are already waiting are printed together, so that a fast stream
            // repeats an item's JSON less often.
            while let Some(event) = next {
                match event {
                    ClientEvent::ThreadLogEntry {
                        subscription_id,
                        entry,
                        ..
                    } if subscription_id == subscription => {
                        let id = changed_item(&entry);
                        items = fold(items, &entry);
                        if !changed.contains(&id) {
                            changed.push(id);
                        }
                    }
                    ClientEvent::ThreadLogSnapshot {
                        subscription_id,
                        items: replaced,
                        ..
                    } if subscription_id == subscription => {
                        items = replaced;
                        changed = items
                            .as_slice()
                            .iter()
                            .map(|item| item.id.clone())
                            .collect();
                    }
                    _ => {}
                }
                taken += 1;
                next = if taken < FOLLOW_BATCH {
                    self.session.waiting_event()?
                } else {
                    None
                };
            }
            self.print_items(&items, &changed, &mut transcript)?;
        }
    }

    /// Subscribes to the log of `thread_id`, and returns the subscription with the items of
    /// its snapshot.
    fn subscribe(&mut self, thread_id: &ThreadId) -> Result<(SubscriptionId, Items), Failure> {
        let subscription = self
            .session
            .client()
            .subscribe_thread_log(thread_id.clone(), None);
        loop {
            match self.session.next_event()? {
                ClientEvent::ThreadLogSnapshot {
                    subscription_id,
                    items,
                    ..
                } if subscription_id == subscription => return Ok((subscription, items)),
                ClientEvent::SubscribeFailed {
                    subscription_id,
                    error,
                } if subscription_id == subscription => {
                    return Err(Failure::request(error.message));
                }
                _ => {}
            }
        }
    }

    /// Prints the items with these ids: a JSON line each, or what they add to the
    /// transcript.
    fn print_items(
        &mut self,
        items: &Items,
        ids: &[ItemId],
        transcript: &mut Transcript,
    ) -> Result<(), Failure> {
        let mut out = String::new();
        for item in ids.iter().filter_map(|id| items.get(id)) {
            if self.cli.json {
                out.push_str(&to_json(item)?);
                out.push('\n');
            } else {
                out.push_str(&transcript.update(item));
            }
        }
        self.print(&out)
    }

    /// Prints what a command did: `json` with `--json`, nothing with `--quiet`, else
    /// `plain`.
    fn report(&mut self, json: &serde_json::Value, plain: &str) -> Result<(), Failure> {
        if self.cli.json {
            self.print_line(&json.to_string())
        } else if self.cli.quiet {
            Ok(())
        } else {
            self.print_line(plain)
        }
    }

    fn print_line(&mut self, line: &str) -> Result<(), Failure> {
        self.print(&format!("{line}\n"))
    }

    fn print(&mut self, text: &str) -> Result<(), Failure> {
        self.stdout
            .write_all(text.as_bytes())
            .and_then(|()| self.stdout.flush())
            .map_err(|error| Failure::output(&error))
    }
}

/// The id of the item that folding `entry` adds or changes.
fn changed_item(entry: &Entry) -> ItemId {
    match &entry.body {
        EntryBody::Create { item } => item.id.clone(),
        // The id `fold` gives the placeholder.
        EntryBody::Patch {
            item_id,
            patch: Patch::Unknown { .. },
        } => ItemId::new(format!("{item_id}#{}", entry.seq)),
        EntryBody::Patch { item_id, .. } => item_id.clone(),
    }
}

/// `path` made absolute against the current directory, as Steady needs it.
fn absolute(path: &str) -> Result<String, Failure> {
    let absolute = std::path::absolute(Path::new(path))
        .map_err(|error| Failure::request(format!("can't resolve {path}: {error}")))?;
    absolute
        .into_os_string()
        .into_string()
        .map_err(|path| Failure::request(format!("{} isn't UTF-8", path.display())))
}

fn to_json(value: &impl serde::Serialize) -> Result<String, Failure> {
    serde_json::to_string(value)
        .map_err(|error| Failure::request(format!("can't encode the output: {error}")))
}

fn unexpected_response() -> Failure {
    Failure::request("Steady answered with something this stead doesn't expect")
}
