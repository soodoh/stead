//! `stead thread …`: the commands on Threads.
//!
//! With `--json`, `new` and `fork` print the Thread, `list` an array of Threads, `show` an array
//! of Thread log items and `search` `{ hits, truncated }`, each in its wire shape.
//! `show --follow` prints one item per line, and a line again each time that item changes, so a
//! reader keeps the last line per item id.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use clap::builder::NonEmptyStringValueParser;
use clap::{ArgAction, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorDetails, MAX_ATTACHMENT_LEN, MAX_MESSAGE_LEN, Outcome, ProfileSwitchTiming, RequestBody,
    RequestError, ResponseBody, SearchItemKind,
};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{
    AccessLevel, ModelOption, ModelOptionValue, THREAD_QUEUE_RECORD_KIND, THREAD_RECORD_KIND,
    Thread, ThreadOptions, ThreadQueue, WorkspaceStrategy,
};
use stead_protocol::thread_log::{
    ContentRef, Item, ItemId, ItemKind, Items, Origin, ThreadId, TurnId, TurnOutcome, changed_item,
    fold,
};

use super::link::{
    Failure, Link, report_outcome, to_json, unexpected_response, write_json, write_line,
};
use super::output::{Transcript, thread_line};
use super::turn::{Fate, TurnWatch};
use super::{Cli, ExitStatus, PROJECT_VARIABLE};
use crate::text::{one_line, outcome_name, wire_name};

/// The variable Steady sets in every Terminal and Harness it launches, to their Thread.
pub(super) const THREAD_VARIABLE: &str = "STEAD_THREAD";

/// How many waiting events `show --follow` takes before it prints what they changed.
const FOLLOW_BATCH: usize = 1000;

/// Access-level CLI values (accepting kebab-case and snake_case).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AccessLevelArg {
    /// Ask before editing files or running commands.
    Supervised,
    /// Edit files without asking, ask before running commands.
    #[value(alias = "auto_accept_edits")]
    AutoAcceptEdits,
    /// Let the Harness decide which actions need approval.
    Auto,
    /// Never ask.
    #[value(alias = "full_access")]
    FullAccess,
}

impl From<AccessLevelArg> for AccessLevel {
    fn from(value: AccessLevelArg) -> Self {
        match value {
            AccessLevelArg::Supervised => Self::Supervised,
            AccessLevelArg::AutoAcceptEdits => Self::AutoAcceptEdits,
            AccessLevelArg::Auto => Self::Auto,
            AccessLevelArg::FullAccess => Self::FullAccess,
        }
    }
}

/// On/off toggle for `--plan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PlanModeArg {
    /// Turn plan mode on.
    On,
    /// Turn plan mode off.
    Off,
}

impl From<PlanModeArg> for bool {
    fn from(value: PlanModeArg) -> Self {
        matches!(value, PlanModeArg::On)
    }
}

/// When `--on-background-work` switches the profile (accepting kebab-case and snake_case).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OnBackgroundWorkArg {
    /// Switch without waiting, which stops the Background work.
    Now,
    /// Switch once no Background work is left.
    #[value(alias = "when_finished")]
    WhenFinished,
}

impl From<OnBackgroundWorkArg> for ProfileSwitchTiming {
    fn from(value: OnBackgroundWorkArg) -> Self {
        match value {
            OnBackgroundWorkArg::Now => Self::Now,
            OnBackgroundWorkArg::WhenFinished => Self::WhenFinished,
        }
    }
}

/// Searchable item kind CLI values (accepting kebab-case and snake_case).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SearchKindArg {
    /// A user message.
    #[value(alias = "user_message")]
    UserMessage,
    /// An assistant message.
    #[value(alias = "assistant_message")]
    AssistantMessage,
    /// A plan.
    Plan,
    /// A Subagent description and prompt.
    #[value(alias = "subagent_prompt")]
    SubagentPrompt,
    /// A tool call input.
    #[value(alias = "tool_call")]
    ToolCall,
}

impl From<SearchKindArg> for SearchItemKind {
    fn from(value: SearchKindArg) -> Self {
        match value {
            SearchKindArg::UserMessage => Self::UserMessage,
            SearchKindArg::AssistantMessage => Self::AssistantMessage,
            SearchKindArg::Plan => Self::Plan,
            SearchKindArg::SubagentPrompt => Self::SubagentPrompt,
            SearchKindArg::ToolCall => Self::ToolCall,
        }
    }
}

/// Thread log origin CLI values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OriginArg {
    /// Recorded live by Steady.
    Live,
    /// Caught up after another program wrote to the Harness session.
    External,
    /// Brought in by Migration.
    Migrated,
}

impl From<OriginArg> for Origin {
    fn from(value: OriginArg) -> Self {
        match value {
            OriginArg::Live => Self::Live,
            OriginArg::External => Self::External,
            OriginArg::Migrated => Self::Migrated,
        }
    }
}

/// The verbs on Threads.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum ThreadCommand {
    /// Create a Thread.
    New {
        /// The directory its agent works in (overrides `--project`; defaults to the current
        /// directory).
        #[arg(long, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
        cwd: Option<String>,
        /// The Project id to start the Thread in (defaults to `$STEAD_PROJECT`).
        #[arg(
            long,
            env = PROJECT_VARIABLE,
            value_name = "ID",
            value_parser = NonEmptyStringValueParser::new()
        )]
        project: Option<String>,
        /// Harness profile slug.
        #[arg(long, value_name = "SLUG", value_parser = NonEmptyStringValueParser::new())]
        profile: Option<String>,
        /// Model name (empty string leaves it to the Harness).
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Effort level (empty string leaves it to the Harness).
        #[arg(long, value_name = "LEVEL")]
        effort: Option<String>,
        /// Model option as `<id>=<value>` (repeatable; empty value clears).
        #[arg(long = "option", action = ArgAction::Append, value_name = "ID=VALUE")]
        option: Vec<String>,
        /// Workspace strategy: `checkout`, `worktree[=<base>]`, or an existing worktree path.
        #[arg(long, value_name = "SPEC", value_parser = NonEmptyStringValueParser::new())]
        workspace: Option<String>,
        /// The Thread's title.
        #[arg(long)]
        title: Option<String>,
        /// Send an initial message right after creating the Thread.
        #[arg(long, value_name = "TEXT")]
        send: Option<String>,
    },
    /// List Threads (active by default).
    List {
        /// Only Threads in this Project id (defaults to `$STEAD_PROJECT`).
        #[arg(
            long,
            env = PROJECT_VARIABLE,
            value_name = "ID",
            value_parser = NonEmptyStringValueParser::new()
        )]
        project: Option<String>,
        /// Show only archived Threads.
        #[arg(long)]
        archived: bool,
        /// Show only pinned Threads.
        #[arg(long)]
        pinned: bool,
    },
    /// Send a Thread's agent a message.
    Send {
        /// The message, or `-` to read it from stdin.
        text: String,
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Block until the message's Turn finishes, and exit 1 unless it completed.
        #[arg(long)]
        wait: bool,
        /// Attach a file (repeatable; uploaded via `attachment_upload`).
        #[arg(long = "attach", action = ArgAction::Append, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
        attach: Vec<String>,
    },
    /// Wait for the Thread's current Turn to finish (exit 1 unless it completed).
    Wait {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Interrupt a Thread's running Turn.
    Interrupt {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Stop a Thread and its Delegated threads, holding their queues.
    Stop {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Pin a Thread to the top of its list.
    Pin {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Unpin a Thread.
    Unpin {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Archive a Thread.
    Archive {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Unarchive a Thread.
    Unarchive {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Rename a Thread.
    Rename {
        /// The new title.
        title: String,
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Manage a Thread's title.
    Title {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Regenerate the title from the user's messages.
        #[arg(long)]
        regenerate: bool,
    },
    /// Permanently delete a Thread.
    Delete {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Confirm permanent deletion without prompting.
        #[arg(long)]
        yes: bool,
    },
    /// Fork a Thread into a new Thread.
    Fork {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Item id to fork at (defaults to the last forkable item).
        #[arg(long, value_name = "ITEM", value_parser = NonEmptyStringValueParser::new())]
        at: Option<String>,
    },
    /// Rewind a Thread back to an earlier item.
    Rewind {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Item id to rewind to.
        #[arg(long, value_name = "ITEM", value_parser = NonEmptyStringValueParser::new())]
        to: String,
        /// Also restore working-tree files from the target Turn's checkpoint.
        #[arg(long)]
        files: bool,
    },
    /// Read or change what a Thread runs on (profile, model, effort, model options, access, plan).
    Options {
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
        /// Harness profile slug.
        #[arg(long, value_name = "SLUG", value_parser = NonEmptyStringValueParser::new())]
        profile: Option<String>,
        /// Model name (empty string leaves it to the Harness).
        #[arg(long, value_name = "NAME")]
        model: Option<String>,
        /// Effort level (empty string leaves it to the Harness).
        #[arg(long, value_name = "LEVEL")]
        effort: Option<String>,
        /// Model option as `<id>=<value>` (repeatable; empty value clears).
        #[arg(long = "option", action = ArgAction::Append, value_name = "ID=VALUE")]
        option: Vec<String>,
        /// Access level.
        #[arg(long, value_enum)]
        access: Option<AccessLevelArg>,
        /// Plan mode (`on` or `off`).
        #[arg(long, value_enum)]
        plan: Option<PlanModeArg>,
        /// When to switch profile if that would stop Background work.
        #[arg(long, value_enum, requires = "profile")]
        on_background_work: Option<OnBackgroundWorkArg>,
    },
    /// Link a pull request or issue URL to a Thread.
    Link {
        /// Pull request or issue URL.
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        url: String,
        /// The Thread to act on.
        #[command(flatten)]
        target: Target,
    },
    /// Search across Thread logs.
    Search {
        /// Query text.
        query: String,
        /// Restrict results to this Project id (defaults to `$STEAD_PROJECT`).
        #[arg(
            long,
            env = PROJECT_VARIABLE,
            value_name = "ID",
            value_parser = NonEmptyStringValueParser::new()
        )]
        project: Option<String>,
        /// Restrict results to this Harness id.
        #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        harness: Option<String>,
        /// Restrict results to items of these kinds (repeatable).
        #[arg(long = "kind", action = ArgAction::Append, value_enum)]
        kind: Vec<SearchKindArg>,
        /// Restrict results to items with this origin.
        #[arg(long, value_enum)]
        origin: Option<OriginArg>,
        /// Maximum number of hits to return.
        #[arg(long)]
        limit: Option<u32>,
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
        /// Print only the last N items.
        #[arg(long, value_name = "N")]
        items: Option<u32>,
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

/// Minimal subset of a `thread` Environment index record needed by the CLI.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ThreadIndexMeta {
    project_id: Option<String>,
    pinned: bool,
    archived: bool,
    offered_model_options: Vec<ModelOption>,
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
        ThreadCommand::New {
            cwd,
            project,
            profile,
            model,
            effort,
            option,
            workspace,
            title,
            send,
        } => invocation.new_thread(NewThreadArgs {
            cwd: cwd.as_deref(),
            project: project.as_deref(),
            profile: profile.clone(),
            model: model.clone(),
            effort: effort.clone(),
            option,
            workspace: workspace.as_deref(),
            title: title.clone(),
            send: send.clone(),
        }),
        ThreadCommand::List {
            project,
            archived,
            pinned,
        } => invocation.list(project.as_deref(), *archived, *pinned),
        ThreadCommand::Send {
            text,
            target,
            wait,
            attach,
        } => invocation.send(target.id(), text.clone(), *wait, attach),
        ThreadCommand::Wait { target } => invocation.wait(target.id()),
        ThreadCommand::Interrupt { target } => invocation.interrupt(target.id()),
        ThreadCommand::Stop { target } => invocation.stop(target.id()),
        ThreadCommand::Pin { target } => invocation.pin(target.id()),
        ThreadCommand::Unpin { target } => invocation.unpin(target.id()),
        ThreadCommand::Archive { target } => invocation.archive(target.id()),
        ThreadCommand::Unarchive { target } => invocation.unarchive(target.id()),
        ThreadCommand::Rename { title, target } => invocation.rename(target.id(), title.clone()),
        ThreadCommand::Title { target, regenerate } => invocation.title(target.id(), *regenerate),
        ThreadCommand::Delete { target, yes } => invocation.delete(target.id(), *yes),
        ThreadCommand::Fork { target, at } => invocation.fork(target.id(), at.as_deref()),
        ThreadCommand::Rewind { target, to, files } => {
            invocation.rewind(target.id(), ItemId::new(to.as_str()), *files)
        }
        ThreadCommand::Options {
            target,
            profile,
            model,
            effort,
            option,
            access,
            plan,
            on_background_work,
        } => invocation.options(
            target.id(),
            OptionsArgs {
                profile: profile.clone(),
                model: model.clone(),
                effort: effort.clone(),
                option,
                access: (*access).map(Into::into),
                plan: (*plan).map(Into::into),
                on_background_work: (*on_background_work).map(Into::into),
            },
        ),
        ThreadCommand::Link { url, target } => invocation.link_url(target.id(), url.clone()),
        ThreadCommand::Search {
            query,
            project,
            harness,
            kind,
            origin,
            limit,
        } => invocation.search(
            query.clone(),
            project.as_deref(),
            harness.clone(),
            kind.iter().copied().map(Into::into).collect(),
            (*origin).map(Into::into),
            *limit,
        ),
        ThreadCommand::Show {
            target,
            follow,
            items,
        } => invocation.show(target.id(), *follow, *items),
    }
}

struct NewThreadArgs<'a> {
    cwd: Option<&'a str>,
    project: Option<&'a str>,
    profile: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    option: &'a [String],
    workspace: Option<&'a str>,
    title: Option<String>,
    send: Option<String>,
}

struct OptionsArgs<'a> {
    profile: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    option: &'a [String],
    access: Option<AccessLevel>,
    plan: Option<bool>,
    on_background_work: Option<ProfileSwitchTiming>,
}

/// One command being carried out.
struct Invocation<'a, 'c, W> {
    cli: &'a Cli,
    link: &'a mut Link<'c>,
    stdout: &'a mut W,
}

impl<W: Write> Invocation<'_, '_, W> {
    fn new_thread(&mut self, args: NewThreadArgs<'_>) -> Result<ExitStatus, Failure> {
        let model_options = parse_model_options(args.option)?;
        let workspace = args
            .workspace
            .map(parse_workspace)
            .transpose()?
            .map(Box::new);
        let has_options = args.profile.is_some()
            || args.model.is_some()
            || args.effort.is_some()
            || !model_options.is_empty();
        let options = has_options.then(|| {
            Box::new(ThreadOptions {
                profile: args.profile,
                model: args.model,
                effort: args.effort,
                model_options,
                access_level: None,
                plan_mode: None,
            })
        });
        let cwd = self.resolve_cwd(args.cwd, args.project)?;
        let body = RequestBody::ThreadCreate {
            cwd,
            title: args.title,
            options,
            workspace,
        };
        let ResponseBody::ThreadCreated { thread } = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        if let Some(text) = args.send {
            let body = RequestBody::ThreadSend {
                thread_id: thread.id.clone(),
                text,
                follow_up: None,
                attachments: Vec::new(),
            };
            match self.link.call(body, |_| {}) {
                Ok(ResponseBody::ThreadSent { .. }) => {}
                Ok(_) => return Err(unexpected_response()),
                Err(mut failure) => {
                    if let Some(message) = failure.message.take() {
                        let detail = message.strip_prefix("stead: ").unwrap_or(&message);
                        failure.message = Some(format!(
                            "stead: created Thread `{}`, but sending failed: {detail}",
                            thread.id
                        ));
                    }
                    return Err(failure);
                }
            }
        }
        if self.cli.json {
            write_json(self.stdout, &thread)?;
        } else {
            self.print_thread(&thread)?;
        }
        Ok(ExitStatus::Ok)
    }

    fn resolve_cwd(&mut self, cwd: Option<&str>, project: Option<&str>) -> Result<String, Failure> {
        if let Some(cwd) = cwd {
            return absolute(cwd);
        }
        let Some(project_id) = project else {
            return absolute(".");
        };
        let ResponseBody::ProjectList { projects } =
            self.link.call(RequestBody::ProjectList, |_| {})?
        else {
            return Err(unexpected_response());
        };
        projects
            .into_iter()
            .find(|project| project.id.as_str() == project_id)
            .map(|project| project.path)
            .ok_or_else(|| Failure::request(format!("there is no Project `{project_id}`")))
    }

    fn list(
        &mut self,
        project: Option<&str>,
        archived: bool,
        pinned: bool,
    ) -> Result<ExitStatus, Failure> {
        let response = self.link.call(RequestBody::ThreadList, |_| {})?;
        let ResponseBody::ThreadList { threads } = response else {
            return Err(unexpected_response());
        };
        let (_, records) = self.link.subscribe_environment_index()?;
        let filtered: Vec<Thread> = threads
            .into_iter()
            .filter(|thread| {
                let meta = records
                    .get(THREAD_RECORD_KIND, thread.id.as_str())
                    .and_then(|value| ThreadIndexMeta::deserialize(value).ok());
                if let Some(wanted) = project {
                    let actual = thread
                        .project_id
                        .as_ref()
                        .map(ProjectId::as_str)
                        .or_else(|| meta.as_ref().and_then(|m| m.project_id.as_deref()));
                    if actual != Some(wanted) {
                        return false;
                    }
                }
                let is_archived = meta.as_ref().is_some_and(|m| m.archived);
                let is_pinned = meta.as_ref().is_some_and(|m| m.pinned);
                if is_archived != archived {
                    return false;
                }
                if pinned && !is_pinned {
                    return false;
                }
                true
            })
            .collect();
        if self.cli.json {
            write_json(self.stdout, &filtered)?;
        } else {
            for thread in &filtered {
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
        attach: &[String],
    ) -> Result<ExitStatus, Failure> {
        let text = if text == "-" { read_stdin()? } else { text };
        let attachments = self.upload_attachments(attach)?;
        // Subscribed before the message is sent, so that every entry after it arrives, in
        // order.
        if wait {
            self.link.subscribe_thread_log(&thread_id, None)?;
        }
        let mut early = Vec::new();
        let body = RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text,
            follow_up: None,
            attachments,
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
        self.finish_turn_fate(&thread_id, Some(&item_id), fate)
    }

    fn upload_attachments(&mut self, paths: &[String]) -> Result<Vec<ContentRef>, Failure> {
        let mut refs = Vec::with_capacity(paths.len());
        for path in paths {
            let file_path = Path::new(path);
            let name = file_path
                .file_name()
                .ok_or_else(|| Failure::request(format!("`{path}` has no file name")))?
                .to_str()
                .ok_or_else(|| Failure::request(format!("the file name of `{path}` isn't UTF-8")))?
                .to_owned();
            let file = File::open(file_path)
                .map_err(|error| Failure::request(format!("can't open `{path}`: {error}")))?;
            let limit = MAX_ATTACHMENT_LEN as u64 + 1;
            let mut bytes = Vec::new();
            file.take(limit)
                .read_to_end(&mut bytes)
                .map_err(|error| Failure::request(format!("can't read `{path}`: {error}")))?;
            if bytes.len() > MAX_ATTACHMENT_LEN {
                return Err(Failure::request(format!(
                    "`{path}` is larger than {MAX_ATTACHMENT_LEN} bytes (10 MiB)"
                )));
            }
            let body = RequestBody::AttachmentUpload { name, bytes };
            let ResponseBody::AttachmentUploaded { attachment } = self.link.call(body, |_| {})?
            else {
                return Err(unexpected_response());
            };
            refs.push(attachment.content_ref);
        }
        Ok(refs)
    }

    fn wait(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let (subscription, items) = self.link.subscribe_thread_log(&thread_id, None)?;
        let current = current_turn_state(&items);
        let fate = match current {
            CurrentTurn::Open(turn_id) => {
                let outcome = self.wait_for_turn_finish(subscription, &turn_id)?;
                Some(Fate::Turn { turn_id, outcome })
            }
            CurrentTurn::WaitingMessage(item_id) => {
                let mut watch = TurnWatch::new(item_id);
                let ended = loop {
                    match self.link.next_event()? {
                        ClientEvent::ThreadLogEntry {
                            subscription_id,
                            entry,
                            ..
                        } if subscription_id == subscription => {
                            if let Some(ended) = watch.observe(&entry) {
                                break ended;
                            }
                        }
                        ClientEvent::ThreadLogSnapshot {
                            subscription_id, ..
                        } if subscription_id == subscription => {
                            return Err(Failure::request(
                                "Steady replaced the Thread log, so how the Turn ended is unknown",
                            ));
                        }
                        _ => {}
                    }
                };
                Some(ended)
            }
            CurrentTurn::LastFinished(turn_id, outcome) => Some(Fate::Turn { turn_id, outcome }),
            CurrentTurn::Idle => None,
        };
        let Some(fate) = fate else {
            self.report(&json!({ "thread_id": thread_id, "idle": true }), "idle")?;
            return Ok(ExitStatus::Ok);
        };
        self.finish_turn_fate(&thread_id, None, fate)
    }

    fn finish_turn_fate(
        &mut self,
        thread_id: &ThreadId,
        item_id: Option<&ItemId>,
        fate: Fate,
    ) -> Result<ExitStatus, Failure> {
        let (mut payload, plain, status) = match fate {
            Fate::Withdrawn => (
                json!({ "thread_id": thread_id, "withdrawn": true }),
                "withdrawn",
                ExitStatus::NegativeAnswer,
            ),
            Fate::Turn { turn_id, outcome } => {
                let status = match outcome {
                    TurnOutcome::Completed => ExitStatus::Ok,
                    TurnOutcome::Failed | TurnOutcome::Interrupted { .. } => {
                        ExitStatus::NegativeAnswer
                    }
                };
                (
                    json!({
                        "thread_id": thread_id,
                        "turn_id": turn_id,
                        "outcome": outcome,
                    }),
                    outcome_name(outcome),
                    status,
                )
            }
        };
        if let Some(item_id) = item_id {
            payload["item_id"] = json!(item_id);
        }
        match self.report(&payload, plain) {
            // A reader that has gone doesn't turn an incomplete Turn into success.
            Err(failure) if failure.status != ExitStatus::Ok => Err(failure),
            _ => Ok(status),
        }
    }

    fn wait_for_turn_finish(
        &mut self,
        subscription: SubscriptionId,
        turn_id: &TurnId,
    ) -> Result<TurnOutcome, Failure> {
        loop {
            match self.link.next_event()? {
                ClientEvent::ThreadLogEntry {
                    subscription_id,
                    entry,
                    ..
                } if subscription_id == subscription => {
                    if let stead_protocol::thread_log::EntryBody::Create { item } = &entry.body
                        && let ItemKind::TurnFinished { outcome } = item.kind
                        && item.scope.is_none()
                        && entry.turn_id.as_ref() == Some(turn_id)
                    {
                        return Ok(outcome);
                    }
                }
                ClientEvent::ThreadLogSnapshot {
                    subscription_id, ..
                } if subscription_id == subscription => {
                    return Err(Failure::request(
                        "Steady replaced the Thread log, so how the Turn ended is unknown",
                    ));
                }
                _ => {}
            }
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

    fn stop(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadStop {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadStopRequested = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(&json!({ "thread_id": thread_id }), "stop requested")?;
        Ok(ExitStatus::Ok)
    }

    fn pin(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadPin {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadPinned = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(&json!({ "thread_id": thread_id, "pinned": true }), "pinned")?;
        Ok(ExitStatus::Ok)
    }

    fn unpin(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadUnpin {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadUnpinned = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id, "pinned": false }),
            "unpinned",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn archive(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadArchive {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadArchived = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id, "archived": true }),
            "archived",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn unarchive(&mut self, thread_id: ThreadId) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadUnarchive {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadUnarchived = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id, "archived": false }),
            "unarchived",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn rename(&mut self, thread_id: ThreadId, title: String) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadRename {
            thread_id: thread_id.clone(),
            title: Some(title.clone()),
        };
        let ResponseBody::ThreadRenamed = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id, "title": title }),
            "renamed",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn title(&mut self, thread_id: ThreadId, regenerate: bool) -> Result<ExitStatus, Failure> {
        if !regenerate {
            return Err(Failure::request(
                "pass --regenerate to regenerate the Thread's title",
            ));
        }
        let body = RequestBody::ThreadRegenerateTitle {
            thread_id: thread_id.clone(),
        };
        let ResponseBody::ThreadTitleRegenerateRequested = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id }),
            "title regeneration requested",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn delete(&mut self, thread_id: ThreadId, yes: bool) -> Result<ExitStatus, Failure> {
        if !yes {
            if !io::stdin().is_terminal() {
                return Err(Failure::request(format!(
                    "refusing to permanently delete Thread `{thread_id}` without --yes"
                )));
            }
            if !confirm(&format!("Delete Thread {thread_id} permanently?"))? {
                self.report(
                    &json!({ "thread_id": thread_id, "deleted": false }),
                    "aborted",
                )?;
                return Ok(ExitStatus::NegativeAnswer);
            }
        }
        let body = RequestBody::ThreadDelete {
            thread_id: thread_id.clone(),
            remove_worktree: false,
        };
        let ResponseBody::ThreadDeleted = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({ "thread_id": thread_id, "deleted": true }),
            "deleted",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn fork(&mut self, thread_id: ThreadId, at: Option<&str>) -> Result<ExitStatus, Failure> {
        let item_id = match at {
            Some(id) => ItemId::new(id),
            None => {
                let (_, items) = self.link.subscribe_thread_log(&thread_id, None)?;
                items
                    .as_slice()
                    .iter()
                    .rev()
                    .find(|item| {
                        item.rewound_by.is_none()
                            && item.scope.is_none()
                            && !is_waiting_user_message(item)
                    })
                    .map(|item| item.id.clone())
                    .ok_or_else(|| Failure::request("the Thread has no item to fork at"))?
            }
        };
        let body = RequestBody::ThreadFork {
            thread_id,
            item_id,
            title: None,
        };
        let ResponseBody::ThreadForked { thread } = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            write_json(self.stdout, &thread)?;
        } else {
            self.print_thread(&thread)?;
        }
        Ok(ExitStatus::Ok)
    }

    fn rewind(
        &mut self,
        thread_id: ThreadId,
        target_item_id: ItemId,
        files: bool,
    ) -> Result<ExitStatus, Failure> {
        let mode = if files {
            stead_protocol::request::RewindMode::FilesToo
        } else {
            stead_protocol::request::RewindMode::ConversationOnly
        };
        let body = RequestBody::ThreadRewind {
            thread_id: thread_id.clone(),
            target_item_id: target_item_id.clone(),
            mode,
        };
        let ResponseBody::ThreadRewound { rewind_id } = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(
            &json!({
                "thread_id": thread_id,
                "target_item_id": target_item_id,
                "rewind_id": rewind_id,
                "mode": mode,
            }),
            "rewound",
        )?;
        Ok(ExitStatus::Ok)
    }

    fn options(
        &mut self,
        thread_id: ThreadId,
        args: OptionsArgs<'_>,
    ) -> Result<ExitStatus, Failure> {
        let has_updates = args.profile.is_some()
            || args.model.is_some()
            || args.effort.is_some()
            || !args.option.is_empty()
            || args.access.is_some()
            || args.plan.is_some();
        if !has_updates {
            let ResponseBody::ThreadList { threads } =
                self.link.call(RequestBody::ThreadList, |_| {})?
            else {
                return Err(unexpected_response());
            };
            let thread = threads
                .into_iter()
                .find(|thread| thread.id == thread_id)
                .ok_or_else(|| Failure::request("there is no such Thread"))?;
            let (_, records) = self.link.subscribe_environment_index()?;
            let offered = records
                .get(THREAD_RECORD_KIND, thread_id.as_str())
                .and_then(|value| ThreadIndexMeta::deserialize(value).ok())
                .map(|meta| meta.offered_model_options)
                .unwrap_or_default();
            if self.cli.json {
                let payload = json!({
                    "thread_id": thread.id,
                    "profile": thread.profile,
                    "model": thread.model,
                    "effort": thread.effort,
                    "model_options": thread.model_options,
                    "access_level": thread.access_level,
                    "plan_mode": thread.plan_mode,
                    "offered_model_options": offered,
                });
                write_json(self.stdout, &payload)?;
            } else {
                self.print(&format_thread_options(&thread, &offered))?;
            }
            return Ok(ExitStatus::Ok);
        }

        let model_options = parse_model_options(args.option)?;
        let profile = args.profile.clone();
        let body = RequestBody::ThreadSetOptions {
            thread_id,
            options: ThreadOptions {
                profile: args.profile,
                model: args.model,
                effort: args.effort,
                model_options,
                access_level: args.access,
                plan_mode: args.plan,
            },
            on_background_work: args.on_background_work,
        };
        let thread = match self.link.request_outcome(body, |_| {})? {
            Outcome::Result(ResponseBody::ThreadOptionsSet { thread }) => thread,
            Outcome::Result(_) => return Err(unexpected_response()),
            Outcome::Error(error) => return Err(options_refusal(error)),
        };
        if self.cli.json {
            write_json(self.stdout, &thread)?;
        } else if !self.cli.quiet {
            // Steady answers with the profile the Thread still has while the switch waits.
            match profile.filter(|profile| *profile != thread.profile) {
                Some(waiting) => self.print_line(&format!(
                    "waiting: the switch to profile `{}`, with any other options given, applies \
                     when the Background work finishes",
                    one_line(&waiting)
                ))?,
                None => self.print(&format_thread_options(&thread, &[]))?,
            }
        }
        Ok(ExitStatus::Ok)
    }

    fn link_url(&mut self, thread_id: ThreadId, url: String) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadLink {
            thread_id: thread_id.clone(),
            url: url.clone(),
        };
        let ResponseBody::ThreadLinked = self.link.call(body, |_| {})? else {
            return Err(unexpected_response());
        };
        self.report(&json!({ "thread_id": thread_id, "url": url }), "linked")?;
        Ok(ExitStatus::Ok)
    }

    fn search(
        &mut self,
        query: String,
        project: Option<&str>,
        harness: Option<String>,
        kinds: Vec<SearchItemKind>,
        origin: Option<Origin>,
        limit: Option<u32>,
    ) -> Result<ExitStatus, Failure> {
        let body = RequestBody::ThreadSearch {
            query,
            project_id: project.map(ProjectId::new),
            harness,
            kinds,
            origin,
            limit,
        };
        let ResponseBody::ThreadSearchResults { hits, truncated } = self.link.call(body, |_| {})?
        else {
            return Err(unexpected_response());
        };
        if self.cli.json {
            write_json(
                self.stdout,
                &json!({ "hits": hits, "truncated": truncated }),
            )?;
        } else if self.cli.quiet {
            for hit in &hits {
                self.print_line(&format!("{}  {}", hit.thread_id, hit.item_id))?;
            }
        } else {
            for hit in &hits {
                self.print_line(&format!(
                    "{}  {}  {}  {}",
                    one_line(hit.thread_id.as_str()),
                    one_line(hit.item_id.as_str()),
                    wire_name(&hit.kind),
                    one_line(&hit.snippet),
                ))?;
            }
            if truncated {
                self.print_line("(results truncated)")?;
            }
        }
        Ok(ExitStatus::Ok)
    }

    fn show(
        &mut self,
        thread_id: ThreadId,
        follow: bool,
        tail: Option<u32>,
    ) -> Result<ExitStatus, Failure> {
        let (subscription, mut items) = self.link.subscribe_thread_log(&thread_id, tail)?;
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

enum CurrentTurn {
    Open(TurnId),
    WaitingMessage(ItemId),
    LastFinished(TurnId, TurnOutcome),
    Idle,
}

fn current_turn_state(items: &Items) -> CurrentTurn {
    let slice = items.as_slice();
    // Any unscoped `TurnFinished` (even one later marked rewound by a mid-Turn Rewind) closes its
    // `TurnId` permanently so the kept `TurnStarted` is never mistaken for an open Turn.
    let finished_turns: HashSet<&TurnId> = slice
        .iter()
        .filter(|item| item.scope.is_none())
        .filter_map(|item| match item.kind {
            ItemKind::TurnFinished { .. } => item.turn_id.as_ref(),
            _ => None,
        })
        .collect();
    if let Some(turn_id) = slice.iter().rev().find_map(|item| {
        if item.scope.is_none()
            && item.rewound_by.is_none()
            && matches!(item.kind, ItemKind::TurnStarted { .. })
        {
            item.turn_id
                .as_ref()
                .filter(|turn_id| !finished_turns.contains(turn_id))
                .cloned()
        } else {
            None
        }
    }) {
        return CurrentTurn::Open(turn_id);
    }
    // A message without a Turn waits for one wherever it is in the log: a steer that the agent
    // didn't read in time comes before the `TurnFinished` of the Turn it was sent to. The oldest
    // one gets the next Turn.
    if let Some(item_id) = slice
        .iter()
        .find(|item| item.rewound_by.is_none() && is_waiting_user_message(item))
        .map(|item| item.id.clone())
    {
        return CurrentTurn::WaitingMessage(item_id);
    }
    if let Some((turn_id, outcome)) = slice.iter().rev().find_map(|item| {
        if item.scope.is_none()
            && item.rewound_by.is_none()
            && let ItemKind::TurnFinished { outcome } = item.kind
            && let Some(turn_id) = &item.turn_id
        {
            Some((turn_id.clone(), outcome))
        } else {
            None
        }
    }) {
        return CurrentTurn::LastFinished(turn_id, outcome);
    }
    CurrentTurn::Idle
}

fn is_waiting_user_message(item: &Item) -> bool {
    item.origin == Origin::Live
        && item.scope.is_none()
        && item.turn_id.is_none()
        && matches!(
            item.kind,
            ItemKind::UserMessage {
                withdrawn: false,
                ..
            }
        )
}

fn parse_model_options(
    raw: &[String],
) -> Result<BTreeMap<String, Option<ModelOptionValue>>, Failure> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let Some((id, value)) = entry.split_once('=') else {
            return Err(Failure::request(format!(
                "--option expects `<id>=<value>`, got `{entry}`"
            )));
        };
        if id.trim().is_empty() {
            return Err(Failure::request("model option id can't be blank"));
        }
        if id.trim() == "effort" {
            return Err(Failure::request(
                "use `--effort` instead of `--option effort=…`",
            ));
        }
        let value = if value.is_empty() {
            None
        } else {
            // Send the value as typed; Steady turns `true` and `false` into a switch where the
            // option is one.
            Some(ModelOptionValue::Choice(value.to_owned()))
        };
        map.insert(id.to_owned(), value);
    }
    Ok(map)
}

fn parse_workspace(raw: &str) -> Result<WorkspaceStrategy, Failure> {
    if raw == "checkout" {
        return Ok(WorkspaceStrategy::Checkout);
    }
    if raw == "worktree" {
        return Ok(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: None,
        });
    }
    if let Some(base) = raw.strip_prefix("worktree=") {
        if base.trim().is_empty() {
            return Err(Failure::request(
                "--workspace worktree=<base> requires a base ref",
            ));
        }
        return Ok(WorkspaceStrategy::NewWorktree {
            base: Some(base.to_owned()),
            branch: None,
        });
    }
    Ok(WorkspaceStrategy::ExistingWorktree {
        path: absolute(raw)?,
    })
}

fn format_model_option_value(value: &ModelOptionValue) -> String {
    match value {
        ModelOptionValue::Switch(on) => on.to_string(),
        ModelOptionValue::Choice(text) => one_line(text),
    }
}

/// Why Steady refused a change of options, with the Background work that a profile switch would
/// stop and the flag that says what to do about it.
fn options_refusal(error: RequestError) -> Failure {
    let mut message = error.message;
    if let Some(ErrorDetails::BackgroundWorkRunning { background_work }) = error.details {
        for entry in background_work {
            message.push_str(&format!(
                "\n  {}: {}",
                wire_name(&entry.kind),
                one_line(&entry.description)
            ));
        }
        message.push_str(
            "\nRun again with `--on-background-work now` to switch and stop that work, or with \
             `--on-background-work when-finished` to switch once it has finished.",
        );
    }
    Failure::request(message)
}

fn format_thread_options(thread: &Thread, offered: &[ModelOption]) -> String {
    let mut out = String::new();
    out.push_str(&format!("profile: {}\n", one_line(&thread.profile)));
    out.push_str(&format!(
        "model: {}\n",
        thread
            .model
            .as_deref()
            .map(one_line)
            .unwrap_or_else(|| "(default)".to_owned())
    ));
    out.push_str(&format!(
        "effort: {}\n",
        thread
            .effort
            .as_deref()
            .map(one_line)
            .unwrap_or_else(|| "(default)".to_owned())
    ));
    out.push_str(&format!("access: {}\n", wire_name(&thread.access_level)));
    out.push_str(&format!(
        "plan: {}\n",
        if thread.plan_mode { "on" } else { "off" }
    ));

    let mut shown_ids = HashSet::new();
    if !offered.is_empty() || !thread.model_options.is_empty() {
        out.push_str("options:\n");
    }
    for option in offered {
        shown_ids.insert(option.id.as_str());
        let value = match &option.value {
            Some(value) => format_model_option_value(value),
            None => match thread.model_options.get(&option.id) {
                Some(chosen) => format!(
                    "(not checked; chosen: {})",
                    format_model_option_value(chosen)
                ),
                None => "(not checked)".to_owned(),
            },
        };
        out.push_str(&format!(
            "  {} ({}) = {}",
            one_line(&option.id),
            one_line(&option.name),
            value
        ));
        if let Some(reason) = &option.held_back {
            out.push_str(&format!(" [held back: {}]", one_line(reason)));
        }
        out.push('\n');
        if !option.description.trim().is_empty() {
            out.push_str(&format!("    {}\n", one_line(&option.description)));
        }
        if option.choices.is_empty() {
            out.push_str("    choices: true, false\n");
        } else {
            let choices: Vec<String> = option
                .choices
                .iter()
                .map(|choice| format!("{} ({})", one_line(&choice.value), one_line(&choice.name)))
                .collect();
            out.push_str(&format!("    choices: {}\n", choices.join(", ")));
        }
    }
    for (id, value) in &thread.model_options {
        if !shown_ids.contains(id.as_str()) {
            out.push_str(&format!(
                "  {} = {}\n",
                one_line(id),
                format_model_option_value(value)
            ));
        }
    }
    out
}

fn read_stdin() -> Result<String, Failure> {
    let limit = MAX_MESSAGE_LEN as u64 + 1;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| Failure::request(format!("can't read message from stdin: {error}")))?;
    if bytes.len() > MAX_MESSAGE_LEN {
        return Err(Failure::request(format!(
            "the message is larger than {MAX_MESSAGE_LEN} bytes (2 MiB)"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| Failure::request("the message from stdin is not valid UTF-8"))
}

/// Asks `question` on the terminal, and whether the user said yes. Nothing else is a yes.
pub(super) fn confirm(question: &str) -> Result<bool, Failure> {
    let mut stderr = io::stderr();
    let _ = write!(stderr, "{question} [y/N] ");
    let _ = stderr.flush();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| Failure::request(format!("can't read confirmation: {error}")))?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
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
