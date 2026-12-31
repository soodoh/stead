//! `stead thread …`: the commands on Threads.
//!
//! With `--json`, `new` prints the Thread, `list` an array of Threads and `show` an array of
//! Thread log items, each in its wire shape. `show --follow` prints one item per line, and
//! a line again each time that item changes, so a reader keeps the last line per item id.

use std::io::Write;
use std::path::Path;

use clap::Subcommand;
use clap::builder::NonEmptyStringValueParser;
use serde::Deserialize;
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{THREAD_QUEUE_RECORD_KIND, Thread, ThreadQueue};
use stead_protocol::thread_log::{ItemId, Items, ThreadId, TurnOutcome, changed_item, fold};

use super::link::{Failure, Link, report_outcome, unexpected_response, write_line};
use super::output::{Transcript, thread_line};
use super::turn::{Fate, TurnWatch};
use super::{Cli, ExitStatus};
use crate::text::outcome_name;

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

/// Runs `command` over a connected `link`.
pub(super) fn run(
    command: &ThreadCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let mut invocation = Invocation { cli, link, stdout };
    match command {
        ThreadCommand::New { cwd, title } => invocation.new_thread(cwd.as_deref(), title.clone()),
        ThreadCommand::List => invocation.list(),
        ThreadCommand::Send { text, target, wait } => {
            invocation.send(target.id(), text.clone(), *wait)
        }
        ThreadCommand::Interrupt { target } => invocation.interrupt(target.id()),
        ThreadCommand::Show { target, follow } => invocation.show(target.id(), *follow),
    }
}

/// One command being carried out.
struct Invocation<'a, 'c, W> {
    cli: &'a Cli,
    link: &'a mut Link<'c>,
    stdout: &'a mut W,
}

impl<W: Write> Invocation<'_, '_, W> {
    fn new_thread(
        &mut self,
        cwd: Option<&str>,
        title: Option<String>,
    ) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadCreate {
            cwd: absolute(cwd.unwrap_or("."))?,
            title,
            options: None,
            workspace: None,
        };
        let ResponseBody::ThreadCreated { thread } = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            self.print_line(&to_json(&thread)?)?;
        } else {
            self.print_thread(&thread)?;
        }
        Ok(ExitStatus::Ok)
    }

    fn list(&mut self) -> Result<ExitStatus, Failure> {
        let response = self.link.call(RequestBody::ThreadList, |_| {})?;
        let ResponseBody::ThreadList { threads } = response else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            self.print_line(&to_json(&threads)?)?;
        } else {
            for thread in &threads {
                self.print_thread(thread)?;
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
        if wait {
            self.subscribe(&thread_id)?;
        }
        let mut early = Vec::new();
        let body = RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text,
            follow_up: None,
            attachments: Vec::new(),
        };
        let response = self.link.call(body, |event| early.push(event))?;
        let ResponseBody::ThreadSent { item_id, queued } = response else {
            return Err(unexpected_response());
        };
        if !wait {
            let mut sent = json!({ "thread_id": thread_id, "item_id": item_id });
            if queued {
                sent["queued"] = true.into();
            }
            self.report(&sent, if queued { "queued" } else { "sent" })?;
            return Ok(ExitStatus::Ok);
        }

        let mut watch = TurnWatch::new(item_id.clone());
        // One that leaves the queue without being sent never gets into the log.
        let mut queue = queued.then(|| QueueWatch::new(self.link, &thread_id, &item_id));
        let mut early = early.into_iter();
        let fate = loop {
            let event = match early.next() {
                Some(event) => event,
                None => self.link.next_event()?,
            };
            match event {
                ClientEvent::ThreadLogEntry { entry, .. } => {
                    if let Some(ended) = watch.observe(&entry) {
                        break ended;
                    }
                }
                ClientEvent::ThreadLogSnapshot {
                    subscription_id,
                    items,
                    ..
                } if queue
                    .as_ref()
                    .is_some_and(|queue| queue.log == Some(subscription_id)) =>
                {
                    if items.get(&item_id).is_none() {
                        break Fate::Withdrawn;
                    }
                    self.link.client().unsubscribe(subscription_id);
                    queue = None;
                }
                ClientEvent::ThreadLogSnapshot { .. } => {
                    return Err(Failure::request(
                        "Steady replaced the Thread log, so how the Turn ended is unknown",
                    ));
                }
                ClientEvent::EnvironmentIndexSnapshot { .. }
                | ClientEvent::EnvironmentIndexChange { .. } => {
                    if let Some(queue) = &mut queue {
                        queue.look(self.link);
                    }
                }
                _ => {}
            }
        };
        let Fate::Turn { turn_id, outcome } = fate else {
            let withdrawn = json!({
                "thread_id": thread_id,
                "item_id": item_id,
                "withdrawn": true,
            });
            let reported = self.report(&withdrawn, "withdrawn");
            return match reported {
                Err(failure) if failure.status != ExitStatus::Ok => Err(failure),
                _ => Ok(ExitStatus::NegativeAnswer),
            };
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
        let response = self.link.call(body, |_| {})?;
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
            let mut next = Some(self.link.next_event()?);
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
                        changed = ids(&items);
                    }
                    _ => {}
                }
                taken += 1;
                next = if taken < FOLLOW_BATCH {
                    self.link.waiting_event()?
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
            .link
            .client()
            .subscribe_thread_log(thread_id.clone(), None);
        loop {
            if let ClientEvent::ThreadLogSnapshot {
                subscription_id,
                items,
                ..
            } = self.link.next_event()?
                && subscription_id == subscription
            {
                return Ok((subscription, items));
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

    /// A Thread in plain text: its line, or only its id with `--quiet`.
    fn print_thread(&mut self, thread: &Thread) -> Result<(), Failure> {
        if self.cli.quiet {
            self.print_line(thread.id.as_str())
        } else {
            self.print_line(&thread_line(thread))
        }
    }

    /// Prints what a command did: `json` with `--json`, nothing with `--quiet`, else
    /// `plain`.
    fn report(&mut self, json: &serde_json::Value, plain: &str) -> Result<(), Failure> {
        report_outcome(self.cli, self.stdout, json, plain)
    }

    fn print_line(&mut self, line: &str) -> Result<(), Failure> {
        write_line(self.stdout, line)
    }

    fn print(&mut self, text: &str) -> Result<(), Failure> {
        self.stdout
            .write_all(text.as_bytes())
            .and_then(|()| self.stdout.flush())
            .map_err(|error| Failure::output(&error))
    }
}

/// Watches a message in a Thread's queue, to tell whether it was sent or cancelled once it is no
/// longer there.
struct QueueWatch {
    thread_id: ThreadId,
    message: ItemId,
    index: SubscriptionId,
    /// The subscription that brings the Thread log as of after the message left the queue. Steady
    /// writes a message that it sends to the log in the same step.
    log: Option<SubscriptionId>,
}

impl QueueWatch {
    fn new(link: &Link<'_>, thread_id: &ThreadId, message: &ItemId) -> Self {
        Self {
            thread_id: thread_id.clone(),
            message: message.clone(),
            index: link.client().subscribe_environment_index(),
            log: None,
        }
    }

    /// Asks for the log once the message has left the queue.
    fn look(&mut self, link: &Link<'_>) {
        let Some((Some(_), records)) = link.client().environment_index(self.index) else {
            return;
        };
        let queue = records.get(THREAD_QUEUE_RECORD_KIND, self.thread_id.as_str());
        let queue = queue.and_then(|queue| ThreadQueue::deserialize(queue).ok());
        let mut queued = queue.iter().flat_map(|queue| &queue.messages);
        if self.log.is_none() && !queued.any(|queued| queued.id == self.message) {
            let log = link
                .client()
                .subscribe_thread_log(self.thread_id.clone(), None);
            self.log = Some(log);
        }
    }
}

/// The ids of every item, in order.
fn ids(items: &Items) -> Vec<ItemId> {
    items
        .as_slice()
        .iter()
        .map(|item| item.id.clone())
        .collect()
}

/// `path` made absolute against the current directory, as Steady needs it.
pub(super) fn absolute(path: &str) -> Result<String, Failure> {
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
