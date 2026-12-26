//! Runs a session reader on one of this machine's Harness homes and prints only counts, to find
//! real-world quirks that recorded and handwritten sessions miss:
//!
//! ```sh
//! cargo run -p stead-harness --example session_check -- <harness> [home]
//! ```
//!
//! `<harness>` is `agy`, `claude`, `codex`, `copilot`, `gemini`, `opencode` or `pi`, and `home`
//! is that Harness's own unless given. It reads every session that the reader lists and never writes to
//! the home. What it prints holds no text, title, path or id of a session, so it can go into a PR.
//! The one string it takes from a session is the wire type of an unrecognized record, and only
//! when that looks like the name of a type. Add each quirk it turns up to the reader's tests as a
//! made-up case, never as a copy of the real session.
//!
//! The entities and tags it counts are leads to look into, not failures: a Harness may store
//! text escaped or wrapped, and a user may write such text too.

// `tests/session_check.rs` includes this file, so these paths count from `examples`.
#[path = "../tests/session_checks/mod.rs"]
#[allow(dead_code)]
mod session_checks;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::ExitCode;

use stead_harness::agy::AgyReader;
use stead_harness::claude::ClaudeReader;
use stead_harness::codex::CodexReader;
use stead_harness::copilot::CopilotReader;
use stead_harness::gemini::GeminiReader;
use stead_harness::opencode::OpencodeReader;
use stead_harness::pi::PiReader;
use stead_harness::reader::{
    DiscoveredSession, FlagReason, GrowthCheck, ReaderError, SessionEvent, SessionReader,
};
use stead_harness::{
    Anchor, ContentBlock, EventKind, NativeSessionId, NoticeLevel, SubagentOutcome, TurnOutcome,
};

use session_checks::{Broken, HomeRules, growth_rule, session_rules};

/// How many anchors of a session the rules read on from. Each takes a read of the session, so
/// checking all of a long one would take hours.
const ANCHOR_LIMIT: usize = 50;

/// A Harness whose sessions can be checked. Add one for each new reader.
pub struct Harness {
    pub name: &'static str,
    default_home: fn() -> Option<PathBuf>,
    pub open: fn(PathBuf) -> Reader,
}

pub const HARNESSES: &[Harness] = &[
    Harness {
        name: "agy",
        default_home: || Some(env::home_dir()?.join(".gemini/antigravity-cli")),
        open: |home| Reader::growing(AgyReader::new(home)),
    },
    Harness {
        name: "claude",
        default_home: || {
            env_path("CLAUDE_CONFIG_DIR").or_else(|| Some(env::home_dir()?.join(".claude")))
        },
        open: |home| Reader::growing(ClaudeReader::new(home)),
    },
    Harness {
        name: "codex",
        default_home: CodexReader::default_home,
        open: |home| Reader::plain(CodexReader::new(home)),
    },
    Harness {
        name: "copilot",
        default_home: CopilotReader::default_home,
        open: |home| Reader::plain(CopilotReader::new(home)),
    },
    Harness {
        name: "gemini",
        default_home: GeminiReader::default_home,
        open: |home| Reader::plain(GeminiReader::new(home)),
    },
    Harness {
        name: "opencode",
        default_home: || {
            let data = env_path("XDG_DATA_HOME").filter(|data| data.is_absolute());
            let data = data.or_else(|| Some(env::home_dir()?.join(".local/share")));
            Some(data?.join("opencode"))
        },
        open: |home| Reader::plain(OpencodeReader::new(home)),
    },
    Harness {
        name: "pi",
        default_home: pi_home,
        open: |home| {
            let is_own = pi_home().as_ref() == Some(&home);
            let mut reader = PiReader::new(home);
            // The variable says where pi keeps the sessions of its own home only.
            if let Some(dir) = env_path("PI_CODING_AGENT_SESSION_DIR").filter(|_| is_own) {
                reader = reader.with_session_dir(dir);
            }
            Reader::growing(reader)
        },
    },
];

fn pi_home() -> Option<PathBuf> {
    env_path("PI_CODING_AGENT_DIR").or_else(|| Some(env::home_dir()?.join(".pi/agent")))
}

/// The path in an environment variable that is set to something.
fn env_path(name: &str) -> Option<PathBuf> {
    let value = env::var_os(name).filter(|value| !value.is_empty())?;
    Some(value.into())
}

/// The reader of one home.
pub struct Reader {
    /// The reader's type, as `std::any::type_name` has it.
    pub type_name: &'static str,
    pub kind: Kind,
}

pub enum Kind {
    Plain(Box<dyn SessionReader>),
    Growing(Box<dyn GrowthCheck>),
}

impl Reader {
    fn plain<R: SessionReader + 'static>(reader: R) -> Self {
        Self {
            type_name: std::any::type_name::<R>(),
            kind: Kind::Plain(Box::new(reader)),
        }
    }

    fn growing<R: GrowthCheck + 'static>(reader: R) -> Self {
        Self {
            type_name: std::any::type_name::<R>(),
            kind: Kind::Growing(Box::new(reader)),
        }
    }

    fn sessions(&self) -> &dyn SessionReader {
        match &self.kind {
            Kind::Plain(reader) => reader.as_ref(),
            Kind::Growing(reader) => reader.as_ref(),
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if run(&args) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Prints the summary that `args` ask for, and returns whether that worked.
pub fn run(args: &[String]) -> bool {
    // A panic's message can quote a session.
    panic::set_hook(Box::new(|_| {}));
    let (name, home) = match args {
        [name] => (name, None),
        [name, home] => (name, Some(PathBuf::from(home))),
        _ => return usage(),
    };
    let Some(harness) = HARNESSES.iter().find(|harness| harness.name == name) else {
        return usage();
    };
    let name = harness.name;
    let home = home.or_else(harness.default_home);
    let Some(home) = home.filter(|home| home.is_dir()) else {
        println!("{name}: there is no home, so there is nothing to check");
        return true;
    };
    match Summary::of(&(harness.open)(home)) {
        Ok(summary) => {
            print!("{name}\n{summary}");
            true
        }
        Err(kind) => {
            eprintln!("{name}: the sessions could not be listed: {kind}");
            false
        }
    }
}

fn usage() -> bool {
    let names: Vec<&str> = HARNESSES.iter().map(|harness| harness.name).collect();
    eprintln!(
        "usage: session_check <harness> [home], where <harness> is one of {}",
        names.join(", ")
    );
    false
}

/// How often each kind of thing was seen.
#[derive(Default)]
struct Counts(BTreeMap<String, usize>);

impl Counts {
    fn add(&mut self, kind: impl Into<String>) {
        *self.0.entry(kind.into()).or_default() += 1;
    }

    fn total(&self) -> usize {
        self.0.values().sum()
    }
}

impl fmt::Display for Counts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (kind, count) in &self.0 {
            writeln!(f, "    {kind}: {count}")?;
        }
        Ok(())
    }
}

/// How many texts of one sort look as if the Harness escaped or wrapped them.
#[derive(Default)]
struct Texts {
    all: usize,
    with_entity: usize,
    starting_with_tag: usize,
}

impl Texts {
    /// Counts one text, which can come in several blocks.
    fn add(&mut self, blocks: &[&str]) {
        let has_entity = |text: &&str| ["&lt;", "&gt;", "&amp;"].iter().any(|e| text.contains(e));
        self.all += 1;
        self.with_entity += usize::from(blocks.iter().any(has_entity));
        self.starting_with_tag +=
            usize::from(blocks.first().is_some_and(|text| starts_with_tag(text)));
    }
}

impl fmt::Display for Texts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}, {} with &lt; &gt; or &amp;, {} starting with a tag",
            self.all, self.with_entity, self.starting_with_tag
        )
    }
}

/// Whether the text starts like `<name>`, `<name attribute>`, `<name/>` or `</name>`.
fn starts_with_tag(text: &str) -> bool {
    let Some(tag) = text.trim_start().strip_prefix('<') else {
        return false;
    };
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let after = tag.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "-_.:".contains(c));
    tag.starts_with(|c: char| c.is_ascii_alphabetic())
        && (after.starts_with('>')
            || after.starts_with("/>")
            || after.starts_with(char::is_whitespace))
}

/// What is printed about a home.
#[derive(Default)]
struct Summary {
    listed: usize,
    read: usize,
    being_written: usize,
    flagged: Counts,
    failed: Counts,
    turns: Counts,
    open_turns: usize,
    open_subagents: usize,
    unrecognized: Counts,
    /// The rules that each session breaks.
    broken: BTreeMap<NativeSessionId, BTreeSet<&'static str>>,
    /// The sessions with a check that the reader panicked in.
    panicked_in_checks: usize,
    over_anchor_limit: usize,
    user_messages: Texts,
    subagent_results: Texts,
    errors: Texts,
}

impl Summary {
    /// Reads every session of the reader's home, or says what kept them from being listed.
    fn of(reader: &Reader) -> Result<Self, String> {
        let sessions = match guarded(|| reader.sessions().discover()) {
            Some(Ok(sessions)) => sessions,
            Some(Err(error)) => return Err(error_kind(&error)),
            None => return Err("the reader panicked".to_owned()),
        };
        let mut summary = Self::default();
        let mut home = HomeRules::default();
        for session in &sessions {
            summary.add(reader, &mut home, session);
        }
        for broken in home.finish() {
            summary.breaks(broken);
        }
        Ok(summary)
    }

    fn add(&mut self, reader: &Reader, home: &mut HomeRules, session: &DiscoveredSession) {
        self.listed += 1;
        if let Some(reason) = &session.flagged {
            self.flagged.add(flag_kind(reason));
            return;
        }
        let id = &session.session_id;
        let events = match guarded(|| reader.sessions().read(id, None)) {
            Some(Ok(events)) => events,
            Some(Err(error)) => return self.failed.add(error_kind(&error)),
            None => return self.failed.add("the reader panicked"),
        };
        self.read += 1;
        self.count(&events, session.being_written);
        // What is added between two reads would look like a broken rule.
        if session.being_written {
            self.being_written += 1;
            return;
        }

        let anchors = anchors_in_order(&events);
        self.over_anchor_limit += usize::from(anchors.len() > ANCHOR_LIMIT);
        let anchors = spread(anchors);
        let mut checks = vec![
            guarded(|| session_rules(reader.sessions(), id, &events, anchors.iter().copied())),
            guarded(|| home.add(reader.sessions(), session, &events)),
        ];
        if let Kind::Growing(reader) = &reader.kind {
            let growth = || growth_rule(reader.as_ref(), id, anchors.iter().copied());
            checks.push(guarded(growth));
        }
        self.panicked_in_checks += usize::from(checks.iter().any(Option::is_none));
        for broken in checks.into_iter().flatten().filter_map(Result::err) {
            self.breaks(broken);
        }
    }

    fn breaks(&mut self, broken: Broken) {
        let rules = self.broken.entry(broken.session).or_default();
        rules.insert(broken.rule.description());
    }

    /// Counts what the whole read of a session holds.
    fn count(&mut self, events: &[SessionEvent], being_written: bool) {
        let mut turn_open = false;
        let mut subagents = BTreeSet::new();
        for event in events {
            match &event.event.kind {
                EventKind::TurnStarted { .. } => turn_open = true,
                EventKind::TurnFinished { outcome } => {
                    turn_open = false;
                    self.turns.add(match outcome {
                        TurnOutcome::Completed => "completed",
                        TurnOutcome::Failed { error } => {
                            self.errors.add(&[error]);
                            "failed"
                        }
                        TurnOutcome::Interrupted => "interrupted",
                        _ => "other",
                    });
                }
                EventKind::UserMessage { content, .. } => {
                    let texts: Vec<&str> = content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    self.user_messages.add(&texts);
                }
                EventKind::SubagentStarted { subagent, .. } => {
                    subagents.insert(subagent);
                }
                EventKind::SubagentFinished {
                    subagent,
                    outcome,
                    result,
                } => {
                    subagents.remove(subagent);
                    if let Some(result) = result {
                        self.subagent_results.add(&[result]);
                    }
                    if let SubagentOutcome::Failed { error } = outcome {
                        self.errors.add(&[error]);
                    }
                }
                // Such as an error that agy records.
                EventKind::Notice {
                    level: NoticeLevel::Error,
                    text,
                } => self.errors.add(&[text]),
                EventKind::Unrecognized { wire_type, .. } => {
                    self.unrecognized.add(type_name_of(wire_type.as_deref()));
                }
                _ => {}
            }
        }
        if !being_written {
            self.open_turns += usize::from(turn_open);
            self.open_subagents += subagents.len();
        }
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "sessions listed: {}", self.listed)?;
        writeln!(f, "  read: {}", self.read)?;
        writeln!(f, "  flagged: {}", self.flagged.total())?;
        write!(f, "{}", self.flagged)?;
        writeln!(f, "  failed: {}", self.failed.total())?;
        write!(f, "{}", self.failed)?;
        writeln!(
            f,
            "  being written, so not held to the rules: {}",
            self.being_written
        )?;
        writeln!(f, "Turns finished: {}", self.turns.total())?;
        write!(f, "{}", self.turns)?;
        writeln!(f, "left open in sessions that aren't being written:")?;
        writeln!(f, "  Turns: {}", self.open_turns)?;
        writeln!(f, "  Subagents: {}", self.open_subagents)?;
        writeln!(f, "Unrecognized events: {}", self.unrecognized.total())?;
        write!(f, "{}", self.unrecognized)?;

        writeln!(f, "sessions that break a rule: {}", self.broken.len())?;
        let mut rules = Counts::default();
        for &rule in self.broken.values().flatten() {
            rules.add(rule);
        }
        write!(f, "{rules}")?;
        writeln!(
            f,
            "  sessions with a check the reader panicked in: {}",
            self.panicked_in_checks
        )?;
        writeln!(
            f,
            "  sessions read on from only {ANCHOR_LIMIT} of their anchors: {}",
            self.over_anchor_limit
        )?;

        writeln!(f, "leads to look into, not failures:")?;
        writeln!(f, "  user messages: {}", self.user_messages)?;
        writeln!(f, "  Subagent results: {}", self.subagent_results)?;
        writeln!(f, "  errors: {}", self.errors)
    }
}

/// Runs `read`, and returns `None` if it panics.
fn guarded<T>(read: impl FnOnce() -> T) -> Option<T> {
    // A reader's only state is a cache that stands a poisoned lock.
    panic::catch_unwind(AssertUnwindSafe(read)).ok()
}

/// The anchors of the events, each once, in the order of the conversation.
fn anchors_in_order(events: &[SessionEvent]) -> Vec<&Anchor> {
    let mut seen = BTreeSet::new();
    let anchors = events
        .iter()
        .filter_map(|event| event.event.anchor.as_ref());
    anchors.filter(|&anchor| seen.insert(anchor)).collect()
}

/// At most [`ANCHOR_LIMIT`] of the anchors, spread over all of them, the first and last included.
fn spread(all: Vec<&Anchor>) -> Vec<&Anchor> {
    if all.len() <= ANCHOR_LIMIT {
        return all;
    }
    (0..ANCHOR_LIMIT)
        .map(|place| all[place * (all.len() - 1) / (ANCHOR_LIMIT - 1)])
        .collect()
}

/// The name of a wire type. It comes from the session, so one that doesn't look like the name of
/// a type is not printed.
fn type_name_of(wire_type: Option<&str>) -> String {
    let Some(name) = wire_type else {
        return "without a type".to_owned();
    };
    // Each part starts with a letter, which no absolute path does.
    let is_name = name.len() <= 64
        && name.split('/').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic())
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        });
    if is_name {
        name.to_owned()
    } else {
        "a type that doesn't look like a name".to_owned()
    }
}

/// The kind of a reason, without its detail, which can quote the session.
fn flag_kind(reason: &FlagReason) -> &'static str {
    match reason {
        FlagReason::MissingTranscript => "no transcript",
        FlagReason::Undecodable { .. } => "can't be decoded",
        FlagReason::Unsupported { .. } => "unsupported version",
        _ => "another reason",
    }
}

/// The kind of an error, without the ids and paths it names.
fn error_kind(error: &ReaderError) -> String {
    match error {
        ReaderError::SessionNotFound(_) => "session not found".to_owned(),
        ReaderError::AnchorNotFound(_) => "anchor not found".to_owned(),
        ReaderError::Flagged(reason) => format!("flagged: {}", flag_kind(reason)),
        ReaderError::Io { source, .. } => format!("I/O error: {:?}", source.kind()),
        _ => "another error".to_owned(),
    }
}
