//! opencode's database, in either layout, as the sessions and messages the reader works on.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, Row, params};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::events::{OpenTurn, open_turn_at_compaction};
use crate::command::{Attachment, ContentBlock};
use crate::event::TurnOutcome;
use crate::instructions;
use crate::reader::{FlagReason, ReaderError};
use crate::sqlite;

/// How long a read waits for a lock opencode holds.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The place of a message that 2.x's import dropped, so that only 1.x's rows hold it. No place in
/// a 2.x session is negative, so no fork holds a copy of it.
const DROPPED_SEQ: i64 = -1;

pub(super) struct Database<'a> {
    connection: &'a Connection,
    /// Whether it has 1.x's tables, which 2.x keeps and no longer writes.
    has_v1: bool,
    has_v2: bool,
    path: PathBuf,
}

/// One session's own row.
pub(super) struct Session {
    pub(super) id: String,
    pub(super) parent_id: Option<String>,
    pub(super) title: Option<String>,
    pub(super) directory: Option<String>,
    pub(super) created: i64,
    pub(super) updated: i64,
    pub(super) fork: Option<Fork>,
    /// The first message of a revert that opencode has staged but not yet carried out.
    pub(super) revert: Option<String>,
    /// When the running or last Turn started, and when the last one ended (2.x).
    pub(super) running_since: Option<i64>,
    pub(super) idle_since: Option<i64>,
    /// Whether 1.x's tables hold it, where only its messages can say that a Turn is
    /// unfinished.
    pub(super) is_v1: bool,
}

/// The fork a 2.x session records.
pub(super) struct Fork {
    pub(super) session_id: String,
    pub(super) message_id: String,
    /// Whether the fork ends before that message rather than with it.
    pub(super) before: bool,
}

/// A message's row, before its data and parts are decoded.
struct MessageRow {
    id: String,
    seq: i64,
    created: i64,
    updated: i64,
    data: String,
    /// Its type in 2.x's table, or `None` for a row of 1.x's.
    kind: Option<String>,
}

impl MessageRow {
    /// What 1.x and 2.x's import order a session's messages by.
    fn place(&self) -> (i64, &str) {
        (self.created, &self.id)
    }
}

/// What 1.x goes by to pick what a run does next, of one of a session's messages.
struct V1Message {
    id: String,
    created: i64,
    kind: V1Kind,
}

enum V1Kind {
    /// Any user message, whatever it reads as.
    User { request: Option<CompactionRequest> },
    Step {
        has_finish: bool,
        /// The message its run took it on, if it is a compaction's summary step.
        summary_on: Option<String>,
    },
}

#[derive(Clone, Copy)]
enum CompactionKind {
    Asked,
    Auto {
        overflow: bool,
    },
    /// Missing or non-boolean `auto` field.
    Other,
}

impl CompactionKind {
    fn from_flags(auto: Option<bool>, overflow: bool) -> Self {
        match auto {
            Some(false) => Self::Asked,
            Some(true) => Self::Auto { overflow },
            None => Self::Other,
        }
    }
}

struct CompactionRequest {
    kind: CompactionKind,
    /// The first message of those that 1.x keeps after the summary. 1.x saves it even if the
    /// summary step failed, but not if the user stopped it.
    tail_start: Option<String>,
}

impl V1Message {
    fn new(id: String, created: i64, data: &Value, parts: &[PartRow<Value>]) -> Self {
        let kind = if data["role"] == "user" {
            let request = parts.iter().find(|part| part.data["type"] == "compaction");
            V1Kind::User {
                request: request.map(|part| CompactionRequest {
                    kind: CompactionKind::from_flags(
                        part.data["auto"].as_bool(),
                        part.data["overflow"] == true,
                    ),
                    tail_start: part.data["tail_start_id"].as_str().map(str::to_owned),
                }),
            }
        } else {
            let parent = data["parentID"].as_str();
            V1Kind::Step {
                has_finish: data["finish"].is_string(),
                summary_on: parent
                    .filter(|_| data["summary"] == true)
                    .map(str::to_owned),
            }
        };
        Self { id, created, kind }
    }

    fn is_user(&self) -> bool {
        matches!(self.kind, V1Kind::User { .. })
    }

    fn request(&self) -> Option<&CompactionRequest> {
        match &self.kind {
            V1Kind::User { request } => request.as_ref(),
            V1Kind::Step { .. } => None,
        }
    }

    fn summary_on(&self) -> Option<&str> {
        match &self.kind {
            V1Kind::User { .. } => None,
            V1Kind::Step { summary_on, .. } => summary_on.as_deref(),
        }
    }

    fn has_finish(&self) -> bool {
        matches!(self.kind, V1Kind::Step { has_finish, .. } if has_finish)
    }
}

/// The compaction request that a 1.x summary step on `parent` is for, going by what the session
/// holds `before` the step.
fn compaction_request<'a>(
    before: &'a [V1Message],
    parent: &str,
) -> Option<(&'a V1Message, &'a CompactionRequest)> {
    let parent_message = before.iter().find(|message| message.id == parent)?;
    let requesting = match parent_message.request() {
        Some(_) => parent_message,
        None => request_to_do(before, parent)?,
    };
    Some((requesting, requesting.request()?))
}

/// The request that a 1.x run takes next when its last user message is `parent`, picked from what
/// the session holds `before` that as `filterCompacted`, `latest` and `runLoop` do.
fn request_to_do<'a>(before: &'a [V1Message], parent: &str) -> Option<&'a V1Message> {
    let parent = before.iter().position(|message| message.id == parent)?;
    // The parent is the last user message the run saw.
    let seen: Vec<&V1Message> = before
        .iter()
        .enumerate()
        .filter(|(index, message)| *index <= parent || !message.is_user())
        .map(|(_, message)| message)
        .collect();

    // 1.x puts the last request that has a tail, up to its summary step, before that tail, and
    // leaves out what is older.
    let moved = || {
        let request = seen.iter().rposition(|message| {
            message
                .request()
                .is_some_and(|request| request.tail_start.is_some())
        })?;
        let summary = seen
            .iter()
            .skip(request)
            .position(|message| message.summary_on() == Some(seen[request].id.as_str()))?;
        let tail_start = seen[request].request()?.tail_start.as_ref()?;
        let tail = seen[..request]
            .iter()
            .position(|message| message.id == *tail_start)?;
        let rest = request + summary + 1;
        Some([request..rest, tail..request, rest..seen.len()])
    };
    let order = moved().unwrap_or([0..0, 0..0, 0..seen.len()]);

    // Only what came after the last step with a `finish` is still to do, and the last goes first.
    let to_do = seen
        .iter()
        .rposition(|message| message.has_finish())
        .map_or(0, |finished| finished + 1);
    order
        .into_iter()
        .flatten()
        .filter(|index| *index >= to_do)
        .map(|index| seen[index])
        .rfind(|message| message.request().is_some())
}

/// A 1.x summary step of a compaction that the user asked for, read once all of its session's
/// messages are.
struct AskedSummary {
    /// Its place among the messages.
    index: usize,
    /// The message its run took it on.
    parent: String,
    asked_at: i64,
    data: Value,
    parts: Vec<PartRow<Value>>,
}

struct AskedSummaryMeta {
    /// Its index in `v1_messages`.
    v1_index: usize,
    /// The message its run took it on.
    parent: String,
    asked_at: i64,
    /// When it ended, if its `finish` and lack of error stop a run (not `"tool-calls"` or
    /// `"unknown"`).
    stops_at: Option<i64>,
}

/// Reads a 1.x summary step of a compaction that the user asked for, going by the messages
/// `before` it, already read, and by all that 1.x goes by.
fn read_asked_summary(
    before: &[Message],
    v1_messages: &[V1Message],
    asked: &AskedSummaryMeta,
    ended_at: Option<i64>,
    unwritten: impl FnOnce() -> Body,
) -> Body {
    // It opens no Turn, however its summary step ended.
    let Some(turn) = open_turn_at_compaction(before, asked.asked_at, &asked.parent) else {
        return Body::Quiet;
    };
    let (ended_at, completes) = match turn {
        // The Turn ends as its answer did, however the compaction ended.
        OpenTurn::Answered => (ended_at, false),
        OpenTurn::Unanswered { completes } => (asked.stops_at, completes),
    };
    match ended_at {
        Some(ended_at)
            if went_on_to_answer(v1_messages, asked.v1_index, &asked.parent, ended_at) =>
        {
            Body::SummaryInRun {
                ended_at,
                non_overflow_auto: false,
            }
        }
        Some(_) => Body::CompactionEnd { completes },
        // One that still runs, or wrote no summary, is a step of the Turn: it says that the
        // run goes on, or how it ended.
        None if matches!(turn, OpenTurn::Unanswered { .. }) => unwritten(),
        None => Body::Quiet,
    }
}

impl AskedSummary {
    /// Its body, going by the messages `before` it, already read, and by all that 1.x goes by.
    fn read(self, before: &[Message], v1_messages: &[V1Message]) -> Body {
        let ended_at = completed_at(&self.data);
        let asked = AskedSummaryMeta {
            v1_index: self.index,
            parent: self.parent,
            asked_at: self.asked_at,
            stops_at: run_end_after_summary(&self.data),
        };
        read_asked_summary(before, v1_messages, &asked, ended_at, || {
            v1_body(self.data, self.parts, false, false)
        })
    }
}

/// Whether a 1.x summary step's run went on to answer after it. opencode ends one only after a
/// step whose parent is the last user message of any kind, so it answers if it got another before
/// the step ended. Not if the last of them requests a compaction and was made after the step: the
/// run does that one next, and ends with it.
fn went_on_to_answer(
    messages: &[V1Message],
    summary_index: usize,
    parent: &str,
    ended_at: i64,
) -> bool {
    messages
        .iter()
        .enumerate()
        .skip_while(|(_, message)| message.id != parent)
        .skip(1)
        .filter(|(_, message)| message.is_user())
        .take_while(|(_, user)| user.created < ended_at)
        .last()
        .is_some_and(|(index, last)| last.request().is_none() || index < summary_index)
}

/// One part row's creation time and payload (raw JSON before decoding, `Value` after).
struct PartRow<T = String> {
    created: i64,
    data: T,
}

/// The parts of one message: when the last of them changed, and each one's row.
type Parts = (i64, Vec<PartRow>);

pub(super) struct Message {
    pub(super) id: String,
    /// Its place in its session.
    pub(super) seq: i64,
    pub(super) created: i64,
    pub(super) updated: i64,
    /// Whether 1.x wrote it and its row is still there.
    pub(super) by_v1: bool,
    /// Whether a revert took back what came after it. opencode only makes one in a session that
    /// nothing runs in, so the run this is part of is over.
    pub(super) reverted_after: bool,
    pub(super) body: Body,
}

pub(super) enum Body {
    /// Something the user sent.
    User(Vec<ContentBlock>),
    /// What 1.x sends a session by itself when a background Subagent is over. It wakes a session
    /// that had stopped.
    Report,
    /// A 1.x message that holds only a subtask, as a command such as `/review` sends it. The user
    /// sent it, but it holds the command's prompt for the Subagent rather than a message they
    /// wrote.
    Subtask,
    /// What 1.x writes to compact a session after a step overflowed the model's context, before
    /// its run goes on. It has no event.
    OverflowCompaction,
    /// A 1.x compaction request that the user asked for (`auto: false`) with no text or files.
    /// It has no event and ends an earlier Subagent `task` call's run.
    ManualCompaction,
    /// The summary step of a 1.x compaction that the user asked for, where a run that had a Turn
    /// going ended: one that took the request while it was still going, or that leaves a prompt or
    /// report unanswered, as one does that redoes the compaction for it. A run can also go on to a
    /// further compaction and end with that one. It tells nothing of its own. One with no such
    /// Turn reads as `Quiet`.
    CompactionEnd {
        /// Whether it completes the Turn, rather than leaves it as its last step says.
        completes: bool,
    },
    /// A summary step of a 1.x compaction that wrote its summary inside a run: one that opencode
    /// started itself, or one that the user asked for after which the run went on. It has no
    /// event, and shows that the run was still going when it ended. `non_overflow_auto` is set for
    /// a non-overflow automatic compaction.
    SummaryInRun {
        ended_at: i64,
        non_overflow_auto: bool,
    },
    /// One step of the model's answer.
    Assistant(Assistant),
    /// A command the user ran in the shell.
    Shell(Shell),
    ModelSwitched {
        model: String,
        effort: Option<String>,
    },
    /// The end of a Turn (2.x).
    Idle(TurnOutcome),
    /// Known, with no event.
    Quiet,
    Unknown {
        wire_type: Option<String>,
        raw: Value,
    },
}

pub(super) struct Assistant {
    pub(super) parts: Vec<Part>,
    /// When opencode saw it end. It stays unset when opencode's process dies during the step.
    pub(super) completed_at: Option<i64>,
    /// Why the step ended, such as `stop` or `tool-calls`.
    pub(super) finish: Option<String>,
    /// Why it failed or was aborted, including a 1.x abort that only its `task` call records.
    pub(super) error: Option<Failure>,
    /// When the last call ended that failed with 1.x's words for one the user turned down.
    /// opencode then stops, though 1.x goes on if `experimental.continue_loop_on_deny` is set.
    pub(super) turned_down_at: Option<i64>,
    /// Set on a step that 2.x imported from 1.x and that stopped opencode: one whose call the
    /// user turned down, or, where 1.x's row shows that it was imported, one that failed, was
    /// aborted or was cut off.
    pub(super) imported_stop: Option<ImportedStop>,
    /// Set on a step of 1.x's, imported or not, that was cut off before it recorded why it ended:
    /// it has neither a `finish` nor an error, and no context overflow explains that. A stop while
    /// opencode waits to retry a request leaves one, and so does a stream that ends without a
    /// finish, after which opencode goes on. In a 1.x session, filled in once all of its messages
    /// are read. There any overflow explains it, as the compaction's summary step says how the run
    /// ended. The import leaves that step out, so on an imported step only an overflow whose
    /// compaction wrote its summary, or whose summary step the reader gets back, does.
    pub(super) cut_off: bool,
    /// What 1.x's row says of the step's end. `None` on a step that 2.x ran itself, and on one
    /// whose row is gone, as for a 2.x fork's copy.
    pub(super) v1_end: Option<V1End>,
}

/// Whether 1.x saw a step that it wrote end.
#[derive(Clone, Copy)]
pub(super) enum V1End {
    /// `completed_at` is when, also on an imported step.
    Recorded,
    Unrecorded,
}

impl V1End {
    fn of(ended: Option<i64>) -> Self {
        ended.map_or(Self::Unrecorded, |_| Self::Recorded)
    }
}

/// What 1.x's rows hold of an imported session's history and 2.x's table doesn't.
#[derive(Default)]
struct OnlyInV1 {
    /// What 2.x's import left out and the reader gets back, with its parts, in order.
    dropped: Vec<(MessageRow, Parts)>,
    /// The first message that a revert in 2.x deleted.
    reverted_from: Option<MessageRow>,
}

/// What 1.x's rows supply for an imported session: per-message metadata, dropped summary steps
/// (asked-compaction summaries, uncompleted automatic summaries after a `tool-calls` step,
/// unwritten automatic summaries that stopped a step's run after a prompt or report came, written
/// non-overflow and unwritten automatic summaries after an answer with no call turned down that no
/// later prompt, waking report, or asked compaction ended, and dropped summaries of a later run
/// before its first step — asked summaries and unwritten automatic summaries) restored at their
/// original `(created, id)` position, and the 1.x message index used to read kept and restored
/// asked-compaction summaries.
#[derive(Default)]
struct V1History {
    rows: BTreeMap<String, V1Row>,
    dropped_summaries: Vec<MessageRow>,
    v1_messages: Vec<V1Message>,
}

/// What 1.x's rows keep of a message that 2.x imported from them, and 2.x's row leaves out.
struct V1Row {
    /// When 1.x saw it end, if it did.
    ended: Option<i64>,
    /// Whether it holds `step-start`, as a step of the model's does and a `!command` doesn't.
    by_the_model: bool,
    /// What became of the compaction, if it is a step that 1.x ran an automatic compaction after
    /// and 2.x's import dropped its summary step.
    compaction: Option<Compaction>,
    /// Precomputed outcome for a 1.x `summary: true` step of an asked compaction after a
    /// `tool-calls` step, a summarized overflow compaction, or a cut-off step whose `seen_at` was
    /// advanced by an earlier written summary (or a duplicate summary sharing a dropped request),
    /// whether 2.x's import kept it in `session_message` or dropped it and `v1_rows` restored it.
    asked_outcome: Option<AskedSummaryOutcome>,
    /// Metadata from any 1.x `summary: true` assistant step.
    summary: Option<V1Summary>,
}

/// Metadata from a 1.x `summary: true` assistant row, so an imported copy reads as `v1_body` or
/// `read_asked_summary` reads the 1.x step.
struct V1Summary {
    /// Whether 1.x recorded a `finish` and no `error`.
    wrote_summary: bool,
    /// Whether its compaction request is a non-overflow automatic compaction (`auto: true`,
    /// `overflow != true`).
    non_overflow_auto: bool,
    /// 1.x's `finish` and `error`, used when decoding an unwritten summary directly from 1.x.
    finish: Option<String>,
    error: Option<Failure>,
    /// Present when `parentID` belongs to an asked compaction (`auto: false`).
    asked: Option<AskedSummaryMeta>,
}

/// How a `summary: true` step reads when 1.x ran its asked compaction after a `tool-calls` step,
/// a summarized overflow compaction, or a cut-off step whose `seen_at` was advanced by an earlier
/// written summary (or duplicated a dropped summary for the same request).
enum AskedSummaryOutcome {
    /// It wrote its summary and the run went on (to another user message, or because `finish` was
    /// `"unknown"` or `"tool-calls"`).
    SummaryInRun { ended_at: i64 },
    /// It wrote its summary and ended the run.
    CompactionEnd { completes: bool },
    /// 1.x reads it as `Body::Quiet` (no open Turn at the compaction, or a written summary with
    /// no `completed` time).
    Quiet,
    /// A second summary sharing the same request as an earlier dropped summary that ended the run.
    DuplicateSummary,
    /// A summary step that wrote no summary (stopped, failed, aborted, or still running), decoded
    /// directly from 1.x's row via `imported_summary_body`.
    Unwritten,
}

/// What became of an automatic compaction that 1.x ran after a step, whose summary step 2.x's
/// import dropped.
enum Compaction {
    /// It followed a step that overflowed the context, which explains why the step records neither
    /// a `finish` nor an error. It wrote its summary, or its summary step is read from 1.x's rows
    /// as a step of its own. One written after another step says nothing of that step.
    OverflowExplained,
    /// Its summary step ended without writing one, at `at`. `overflow` says whether the step
    /// overflowed the context, rather than recorded a `finish`. `overflow_explained` is set when
    /// a later overflow compaction followed this stopped summary step (when `error` is `None`),
    /// explaining why it ended without a `finish` or error.
    Stopped {
        overflow: bool,
        at: i64,
        error: Option<Failure>,
        overflow_explained: bool,
    },
}

/// What says when such an imported step ended.
#[derive(Clone, Copy)]
pub(super) enum ImportedStop {
    /// `completed_at`, taken from 1.x's row.
    ByStep,
    /// `turned_down_at`: without 1.x's row, `completed_at` is 2.x's date, which can be late.
    ByCall,
}

impl Assistant {
    /// Says whether a step stopped opencode, for one that 2.x imported, or that the import dropped
    /// and the reader gets back, going by what 1.x's rows keep of it. `completed_at` is 1.x's.
    fn stop_as_1x_did(&mut self, row: &V1Row) {
        // The run went on to the compaction, and ended with its summary step, which the import
        // leaves out. So the step ends when and as that one did. A later run can start one too,
        // after a step that stopped opencode, which says nothing of that step.
        if let Some(Compaction::Stopped {
            overflow,
            at,
            error,
            ..
        }) = &row.compaction
            && if *overflow {
                self.ended_without_a_reason()
            } else {
                self.goes_on_after_its_calls()
            }
        {
            self.completed_at = Some(*at);
            self.finish = None;
            self.error = error.clone();
        }
        let went_on = matches!(
            row.compaction,
            Some(
                Compaction::OverflowExplained
                    | Compaction::Stopped {
                        overflow_explained: true,
                        ..
                    }
            )
        );
        self.cut_off = !went_on && self.ended_without_a_reason();
        let ended_badly = self.error.is_some() || self.cut_off;
        self.imported_stop = stop_dated_by_1x(self.turned_down_at, ended_badly);
    }

    /// Whether it ended and records no reason: neither a `finish` nor an error.
    pub(super) fn ended_without_a_reason(&self) -> bool {
        self.completed_at.is_some() && self.finish.is_none() && self.error.is_none()
    }

    /// Whether its run goes on once its tool calls are done.
    pub(super) fn goes_on_after_its_calls(&self) -> bool {
        self.finish.as_deref() == Some("tool-calls")
            && self.error.is_none()
            && self.turned_down_at.is_none()
    }

    /// When an imported step that stopped opencode ended.
    pub(super) fn imported_stop_at(&self) -> Option<i64> {
        match self.imported_stop? {
            ImportedStop::ByStep => self.completed_at,
            ImportedStop::ByCall => self.turned_down_at,
        }
    }
}

/// The imported stop of a step whose end 1.x's row dates.
fn stop_dated_by_1x(turned_down_at: Option<i64>, ended_badly: bool) -> Option<ImportedStop> {
    (turned_down_at.is_some() || ended_badly).then_some(ImportedStop::ByStep)
}

#[derive(Clone)]
pub(super) struct Failure {
    /// Whether it was interrupted rather than failed.
    pub(super) aborted: bool,
    pub(super) message: String,
}

pub(super) enum Part {
    Text(String),
    Reasoning(String),
    Tool(Tool),
    Unknown {
        wire_type: Option<String>,
        raw: Value,
    },
}

pub(super) struct Tool {
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) state: ToolState,
    /// When it started running (`state.time.start` or `part.time_created` in 1.x).
    pub(super) started: Option<i64>,
    /// When it got its result.
    pub(super) ended: Option<i64>,
    pub(super) child: Option<Child>,
}

/// The Subagent session a call started or continued.
pub(super) struct Child {
    pub(super) id: String,
    /// Whether the call gets its result only once the Subagent is over, rather than while it runs
    /// in the background.
    pub(super) waited_for: bool,
}

pub(super) enum ToolState {
    Completed(String),
    Failed(String),
    /// It has no result yet.
    Open,
}

pub(super) struct Shell {
    pub(super) id: String,
    pub(super) command: String,
    pub(super) output: Option<String>,
    /// Whether it succeeded, or `None` while it runs.
    pub(super) succeeded: Option<bool>,
}

/// Runs `query` on the database in `home`, or returns `None` if there is none.
pub(super) fn with_database<T>(
    home: &Path,
    query: impl Fn(&Database<'_>) -> Result<T, ReaderError>,
) -> Result<Option<Result<T, ReaderError>>, ReaderError> {
    let path = home.join("opencode.db");
    if !path
        .try_exists()
        .map_err(|source| io_error(&path, source))?
    {
        return Ok(None);
    }
    let logged = || fs::metadata(sqlite::beside(&path, "-wal")).is_ok_and(|log| log.len() > 0);
    let changed = || -> Option<SystemTime> { fs::metadata(&path).ok()?.modified().ok() };
    let read = || {
        sqlite::read(&path, |connection| {
            connection.busy_timeout(BUSY_TIMEOUT)?;
            // One transaction, so that every query sees the same moment.
            connection.execute_batch("BEGIN")?;
            let tables = tables(connection)?;
            Ok(Database::new(connection, &path, &tables).and_then(|database| query(&database)))
        })
        .map_err(|source| io_error(&path, source))
    };
    let (was_logged, before) = (logged(), changed());
    let mut result = read();
    // Without a log, the file is read as immutable, which sees no lock. So that read only counts
    // if nothing wrote meanwhile.
    if !was_logged && (logged() || changed() != before) {
        result = read();
    }
    result.map(Some)
}

fn tables(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement =
        connection.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

fn io_error(path: &Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: path.to_owned(),
        source,
    }
}

fn undecodable(detail: impl Into<String>) -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable {
        detail: detail.into(),
    })
}

impl<'a> Database<'a> {
    fn new(
        connection: &'a Connection,
        path: &Path,
        tables: &[String],
    ) -> Result<Self, ReaderError> {
        let has = |name: &str| tables.iter().any(|table| table == name);
        let has_v1 = has("session") && has("message") && has("part");
        let has_v2 = has("session_v2");
        if !has_v1 && !has_v2 {
            return Err(undecodable("it holds no opencode session tables"));
        }
        Ok(Self {
            connection,
            has_v1,
            has_v2,
            path: path.to_owned(),
        })
    }

    fn rows<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        decode: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReaderError> {
        rows(self.connection, &self.path, sql, params, decode)
    }

    /// Every session, oldest first.
    pub(super) fn sessions(&self) -> Result<Vec<Session>, ReaderError> {
        let mut sessions = Vec::new();
        if self.has_v2 {
            sessions = self.session_rows(
                false,
                "SELECT id, parent_id, title, directory, time_created, time_updated, revert, \
                 fork_session_id, fork_boundary, time_busy, time_idle FROM session_v2",
            )?;
        }
        if self.has_v1 && !self.is_import_done()? {
            let imported: BTreeSet<String> =
                sessions.iter().map(|session| session.id.clone()).collect();
            let rest = self.session_rows(
                true,
                "SELECT id, parent_id, title, directory, time_created, time_updated, revert, \
                 NULL, NULL, NULL, NULL FROM session",
            )?;
            sessions.extend(
                rest.into_iter()
                    .filter(|session| !imported.contains(&session.id)),
            );
        }
        sessions.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        Ok(sessions)
    }

    /// Whether 2.x has brought every 1.x session into its own tables, after which one that is
    /// only in 1.x's was deleted.
    fn is_import_done(&self) -> Result<bool, ReaderError> {
        if !self.has_v2 {
            return Ok(false);
        }
        let states = self.rows(
            "SELECT value FROM kv WHERE key = 'migration.v1-v2'",
            [],
            |row| row.get::<_, String>(0),
        )?;
        Ok(states.iter().any(|state| {
            serde_json::from_str::<Value>(state).is_ok_and(|state| state["phase"] == "completed")
        }))
    }

    fn session_rows(&self, is_v1: bool, sql: &str) -> Result<Vec<Session>, ReaderError> {
        self.rows(sql, [], |row| {
            let title: Option<String> = row.get(2)?;
            let directory: String = row.get(3)?;
            let revert: Option<String> = row.get(6)?;
            let fork_session: Option<String> = row.get(7)?;
            let boundary: Option<String> = row.get(8)?;
            let fork = fork_session
                .zip(boundary.and_then(|json| serde_json::from_str::<Boundary>(&json).ok()))
                .map(|(session_id, boundary)| Fork {
                    session_id,
                    before: boundary.kind == "before",
                    message_id: boundary.message_id,
                });
            Ok(Session {
                id: row.get(0)?,
                parent_id: row.get(1)?,
                title: title.filter(|title| !is_placeholder(title)),
                directory: Some(directory).filter(|directory| !directory.is_empty()),
                created: row.get(4)?,
                updated: row.get(5)?,
                fork,
                revert: revert
                    .and_then(|json| serde_json::from_str::<Revert>(&json).ok())
                    .map(|revert| revert.message_id),
                running_since: row.get(9)?,
                idle_since: row.get(10)?,
                is_v1,
            })
        })
    }

    /// A session's own messages, in order, up to the one a staged revert starts at. A session
    /// that 2.x imported also gets back, from 1.x's rows, what the import dropped.
    pub(super) fn messages(&self, session: &Session) -> Result<Vec<Message>, ReaderError> {
        let (messages, parts) = if session.is_v1 {
            (
                "SELECT id, 0, time_created, time_updated, data, NULL FROM message \
                 WHERE session_id = ?1 ORDER BY time_created, id",
                "SELECT message_id, time_created, time_updated, data FROM part \
                 WHERE session_id = ?1 ORDER BY message_id, id",
            )
        } else {
            (
                "SELECT id, seq, time_created, time_updated, data, type FROM session_message \
                 WHERE session_id = ?1 ORDER BY seq",
                "SELECT message_id, time_created, time_updated, data FROM session_part \
                 WHERE session_id = ?1 ORDER BY message_id, ordinal",
            )
        };

        let mut parts_of = self.parts(parts, params![session.id])?;

        let mut rows = self.rows(messages, params![session.id], |row| {
            Ok(MessageRow {
                id: row.get(0)?,
                seq: row.get(1)?,
                created: row.get(2)?,
                updated: row.get(3)?,
                data: row.get(4)?,
                kind: row.get(5)?,
            })
        })?;
        let mut v1_rows = BTreeMap::new();
        let mut imported_v1_messages = Vec::new();
        // The index in `rows` of what comes after the messages that a committed revert deleted.
        let mut reverted_at = None;
        if !session.is_v1 {
            let OnlyInV1 {
                dropped,
                reverted_from,
            } = self.only_in_v1(session, &rows)?;
            let insertion_index = |rows: &[MessageRow], row: &MessageRow| {
                let at = rows.iter().position(|other| other.place() > row.place());
                at.unwrap_or(rows.len())
            };
            let kept: BTreeSet<String> = rows.iter().map(|row| row.id.clone()).collect();
            for (row, parts) in dropped {
                parts_of.insert(row.id.clone(), parts);
                rows.insert(insertion_index(&rows, &row), row);
            }
            let row_updated: BTreeMap<String, i64> = rows
                .iter()
                .map(|row| {
                    let parts_updated = parts_of.get(&row.id).map_or(0, |&(updated, _)| updated);
                    (row.id.clone(), row.updated.max(parts_updated))
                })
                .collect();
            let V1History {
                rows: v1,
                dropped_summaries,
                v1_messages,
            } = self.v1_rows(
                session,
                &kept,
                &row_updated,
                reverted_from.as_ref().map(|from| from.id.as_str()),
            )?;
            for row in dropped_summaries {
                if !rows.iter().any(|existing| existing.id == row.id) {
                    rows.insert(insertion_index(&rows, &row), row);
                }
            }
            reverted_at = reverted_from
                .as_ref()
                .map(|from| insertion_index(&rows, from));
            v1_rows = v1;
            imported_v1_messages = v1_messages;
        }
        let mut messages: Vec<Message> = Vec::new();
        // The same messages as `messages`, in a 1.x session.
        let mut v1_messages: Vec<V1Message> = Vec::new();
        let mut asked_summaries = Vec::new();
        let read_summary =
            |row: &V1Row, summary: &V1Summary, is_kept: bool, before: &[Message]| -> Body {
                if let Some(outcome) = row.asked_outcome.as_ref() {
                    let applies = matches!(outcome, AskedSummaryOutcome::DuplicateSummary)
                        || step_uses_asked_outcome(before);
                    if applies {
                        return match outcome {
                            AskedSummaryOutcome::CompactionEnd { completes } => {
                                Body::CompactionEnd {
                                    completes: *completes,
                                }
                            }
                            AskedSummaryOutcome::SummaryInRun { ended_at } => Body::SummaryInRun {
                                ended_at: *ended_at,
                                non_overflow_auto: false,
                            },
                            AskedSummaryOutcome::Quiet | AskedSummaryOutcome::DuplicateSummary => {
                                Body::Quiet
                            }
                            AskedSummaryOutcome::Unwritten => imported_summary_body(row, summary),
                        };
                    }
                    if !is_kept {
                        return Body::Quiet;
                    }
                }
                match &summary.asked {
                    Some(asked) => {
                        read_asked_summary(before, &imported_v1_messages, asked, row.ended, || {
                            imported_summary_body(row, summary)
                        })
                    }
                    None => imported_summary_body(row, summary),
                }
            };
        for (index, row) in rows.into_iter().enumerate() {
            let MessageRow {
                id,
                seq,
                created,
                updated,
                data,
                kind,
            } = row;
            if session.revert.as_deref() == Some(id.as_str()) {
                if let Some(last) = messages.last_mut() {
                    last.reverted_after = true;
                }
                break;
            }
            let (parts_updated, parts) = parts_of.remove(&id).unwrap_or_default();
            let json = |text: &str| {
                serde_json::from_str::<Value>(text)
                    .map_err(|error| undecodable(format!("message {id} isn't JSON: {error}")))
            };
            let mut data = json(&data)?;
            // Only an imported step has a row in both, and 2.x's date for its end can be late.
            let v1_row = v1_rows.remove(&id);
            if kind.as_deref() == Some("assistant")
                && let Some(ended) = v1_row.as_ref().and_then(|row| row.ended)
                && let Some(completed) = data.pointer_mut("/time/completed")
            {
                *completed = ended.into();
            }
            let parts = parts
                .into_iter()
                .map(|part| {
                    Ok(PartRow {
                        created: part.created,
                        data: json(&part.data)?,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let strip_instructions = session.parent_id.is_none();
            let (seq, body) = match kind {
                Some(kind) => {
                    let body = if kind == "assistant"
                        && let Some(row) = v1_row.as_ref()
                        && let Some(summary) = row.summary.as_ref()
                    {
                        read_summary(row, summary, true, &messages)
                    } else {
                        let parts = parts.into_iter().map(|part| part.data).collect();
                        v2_body(kind, data, parts, v1_row.as_ref(), strip_instructions)
                    };
                    (seq, body)
                }
                None if session.is_v1 => {
                    let message = V1Message::new(id.clone(), created, &data, &parts);
                    let request = message.summary_on().and_then(|parent| {
                        let (requesting, request) = compaction_request(&v1_messages, parent)?;
                        Some((parent, requesting.created, request.kind))
                    });
                    let body = match request {
                        Some((parent, asked_at, CompactionKind::Asked)) => {
                            asked_summaries.push(AskedSummary {
                                index: messages.len(),
                                parent: parent.to_owned(),
                                asked_at,
                                data,
                                parts,
                            });
                            // Until it is read, below.
                            Body::Quiet
                        }
                        Some((_, _, CompactionKind::Auto { overflow: false })) => {
                            v1_body(data, parts, true, strip_instructions)
                        }
                        _ => v1_body(data, parts, false, strip_instructions),
                    };
                    v1_messages.push(message);
                    (i64::try_from(index).unwrap_or(i64::MAX), body)
                }
                // What the import dropped: subtask commands and their `task` steps from
                // `only_in_v1`, or summary steps restored by `v1_rows`.
                None => {
                    let body = match v1_row
                        .as_ref()
                        .and_then(|row| Some((row, row.summary.as_ref()?)))
                    {
                        Some((row, summary)) => read_summary(row, summary, false, &messages),
                        None => {
                            let mut body = v1_body(data, parts, false, strip_instructions);
                            if let Body::Assistant(step) = &mut body
                                && let Some(row) = &v1_row
                            {
                                step.stop_as_1x_did(row);
                            }
                            body
                        }
                    };
                    (seq, body)
                }
            };
            messages.push(Message {
                seq,
                id,
                created,
                updated: updated.max(parts_updated),
                by_v1: session.is_v1 || v1_row.is_some(),
                reverted_after: reverted_at == Some(index + 1),
                body,
            });
        }
        if session.is_v1 {
            // In order, as each one goes by how the earlier ones read.
            for summary in asked_summaries {
                let index = summary.index;
                messages[index].body = summary.read(&messages[..index], &v1_messages);
            }
            mark_cut_off(&mut messages);
        }
        Ok(messages)
    }

    /// What 1.x's rows keep of each message of an imported session, by message id. 2.x keeps those
    /// rows, and its import leaves some of what they say out of its own. It dates a step's end
    /// from when its row was last written, which for a copy that a 1.x fork made is when it
    /// forked. `reverted_from` is the first message that a revert in 2.x deleted.
    fn v1_rows(
        &self,
        session: &Session,
        kept: &BTreeSet<String>,
        row_updated: &BTreeMap<String, i64>,
        reverted_from: Option<&str>,
    ) -> Result<V1History, ReaderError> {
        if !self.has_v1 {
            return Ok(V1History::default());
        }
        struct V1PartRow {
            message: String,
            kind: String,
            auto: Option<bool>,
            overflow: bool,
            tail_start: Option<String>,
            is_prompt_text: bool,
            is_report_text: bool,
            is_turned_down: bool,
            is_cancelled_task: bool,
            is_shell_tool: bool,
            is_visible: bool,
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum UnendedKind {
            /// Has an error, a cancelled `task` call with `finish: "tool-calls"`, or a turned-down
            /// call (`open_turn_at_compaction` treats it as `ended_its_run`).
            EndedRun,
            /// `finish` is neither `None` nor `"tool-calls"` (and not `EndedRun`):
            /// `open_turn_at_compaction` treats it as `OpenTurn::Answered` unless `parent`
            /// started a run.
            Answer,
            /// `finish` is `None` or `"tool-calls"` (and not `EndedRun`):
            /// `open_turn_at_compaction` falls back to `seen = updated`.
            NonAnswer,
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum StepKind {
            /// `finish: "tool-calls"`, ended, no error, no turned-down call, and no cancelled
            /// `task` call.
            ToolCalls,
            /// Ended with another `finish`, no error, and no turned-down call.
            Answer,
            /// Ended with an error, a turned-down call, or `finish: "tool-calls"` with a
            /// cancelled `task` call.
            EndedRun,
            /// Ended with neither `finish` nor an error (cut off or overflowed).
            CutOff,
            /// Recorded no `time.completed` in 1.x.
            Unended(UnendedKind),
        }
        struct V1MessageRow {
            id: String,
            created: i64,
            updated: i64,
            ended: Option<i64>,
            is_step: bool,
            is_user: bool,
            is_summary: bool,
            summary_parent: Option<String>,
            finish: Option<String>,
            has_error: bool,
            error: Option<Failure>,
        }
        impl V1MessageRow {
            fn as_dropped_row(&self) -> MessageRow {
                MessageRow {
                    id: self.id.clone(),
                    seq: DROPPED_SEQ,
                    created: self.created,
                    updated: self.updated,
                    data: "{}".to_owned(),
                    kind: None,
                }
            }

            /// Classifies a non-summary assistant step or an unwritten summary step (`Body::Assistant`)
            /// as `open_turn_at_compaction` sees it.
            fn step_kind(&self, is_cancelled_subtask: bool, is_turned_down: bool) -> StepKind {
                let ended_its_run = self.has_error
                    || (self.finish.as_deref() == Some("tool-calls") && is_cancelled_subtask)
                    || is_turned_down;
                if self.ended.is_none() {
                    let unended = if ended_its_run {
                        UnendedKind::EndedRun
                    } else if self
                        .finish
                        .as_deref()
                        .is_some_and(|finish| finish != "tool-calls")
                    {
                        UnendedKind::Answer
                    } else {
                        UnendedKind::NonAnswer
                    };
                    StepKind::Unended(unended)
                } else if ended_its_run {
                    StepKind::EndedRun
                } else {
                    match self.finish.as_deref() {
                        Some("tool-calls") => StepKind::ToolCalls,
                        Some(_) => StepKind::Answer,
                        None => StepKind::CutOff,
                    }
                }
            }
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum WaitingKind {
            Prompt,
            Report,
        }
        /// How `v1_rows` classifies an asked compaction (`auto: false`) against the current run
        /// state, mirroring `open_turn_at_compaction`.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum AskedClassification {
            /// Prior step continues (`ToolCalls` or summarized overflow).
            Continuing { completes: bool },
            /// `OpenTurn::Unanswered { completes: false }`.
            Unanswered,
            /// `OpenTurn::Answered`: ends the run only when `ended` is `Some` and
            /// `!went_on_to_answer`.
            Answered,
            /// `CutOff` whose `seen_at` was advanced past `ended` by a written summary, so
            /// `v1_rows` precomputes `AskedSummaryOutcome` directly.
            CutOffAfterSummary { has_open_turn: bool },
            /// A kept second summary sharing the same request as an earlier dropped summary that
            /// ended the run.
            DuplicateOfDropped,
            /// No open Turn (`open_turn_at_compaction` returns `None`).
            Quiet,
        }
        /// The step a non-restored automatic compaction attaches to.
        #[derive(Clone, Copy)]
        struct AutoStepTarget<'a> {
            id: &'a str,
            step_index: usize,
            kind: StepKind,
            summarized_overflow: bool,
            /// Whether a prompt or report came after the step.
            has_waiting: bool,
            /// Whether a prompt or report came after the step ended.
            waiting_after_end: bool,
            ended_by_summary: bool,
        }
        impl AutoStepTarget<'_> {
            /// Whether an automatic compaction that ended without a summary stopped this step's run.
            fn matches_stopped(&self, overflow: bool) -> bool {
                if overflow {
                    self.kind == StepKind::CutOff && !self.summarized_overflow
                } else {
                    self.kind == StepKind::ToolCalls
                }
            }
        }
        enum RunState<'a> {
            /// No step yet, or a `CompactionEnd` ended the previous run.
            NoStep {
                waiting: bool,
                ended_by_dropped_request: Option<&'a str>,
            },
            /// Inside or after a step (non-summary or unwritten summary decoded as
            /// `Body::Assistant`).
            AfterStep {
                id: &'a str,
                step_index: usize,
                kind: StepKind,
                ended: Option<i64>,
                seen_at: Option<i64>,
                last_waiting_at: Option<i64>,
                waiting_before_end: bool,
                waiting_after_end: bool,
                /// Whether a prompt at/after `ended`, or a report there with nothing already
                /// waiting during the step, ended an answer step's run.
                answer_run_ended: bool,
                summarized_overflow: bool,
                /// Whether a written non-overflow automatic compaction kept this answer's run
                /// going past `ended`.
                continued_by_summary: bool,
                /// Whether it is a compaction's summary step, or ended as one did.
                ended_by_summary: bool,
            },
        }
        struct V1RunTracker<'a> {
            state: RunState<'a>,
        }
        impl<'a> V1RunTracker<'a> {
            fn new() -> Self {
                Self {
                    state: RunState::NoStep {
                        waiting: false,
                        ended_by_dropped_request: None,
                    },
                }
            }
            fn record_step(
                &mut self,
                id: &'a str,
                step_index: usize,
                kind: StepKind,
                ended: Option<i64>,
                updated: i64,
            ) {
                let seen_at = match kind {
                    StepKind::Unended(UnendedKind::NonAnswer) => Some(updated),
                    _ => ended,
                };
                self.state = RunState::AfterStep {
                    id,
                    step_index,
                    kind,
                    ended,
                    seen_at,
                    last_waiting_at: None,
                    waiting_before_end: false,
                    waiting_after_end: false,
                    answer_run_ended: false,
                    summarized_overflow: false,
                    continued_by_summary: false,
                    ended_by_summary: false,
                };
            }
            /// Records a summary step that wrote no summary and reads as its own step.
            fn record_summary_step(
                &mut self,
                message: &'a V1MessageRow,
                step_index: usize,
                updated: i64,
            ) {
                self.record_step(
                    message.id.as_str(),
                    step_index,
                    message.step_kind(false, false),
                    message.ended,
                    updated,
                );
                if let RunState::AfterStep {
                    ended_by_summary, ..
                } = &mut self.state
                {
                    *ended_by_summary = true;
                }
            }
            /// Updates the active `AfterStep` in place when `Compaction::Stopped` mutates its
            /// target step via `Assistant::stop_as_1x_did`. No message waits after that step yet.
            fn stop_step(&mut self, index: usize, at: i64, has_error: bool) {
                if let RunState::AfterStep {
                    step_index,
                    kind,
                    ended,
                    seen_at,
                    ended_by_summary,
                    ..
                } = &mut self.state
                {
                    *step_index = index;
                    *kind = if has_error {
                        StepKind::EndedRun
                    } else {
                        StepKind::CutOff
                    };
                    *ended = Some(at);
                    *seen_at = Some(at);
                    *ended_by_summary = true;
                }
            }
            fn step_index(&self) -> Option<usize> {
                match self.state {
                    RunState::NoStep { .. } => None,
                    RunState::AfterStep { step_index, .. } => Some(step_index),
                }
            }
            fn mark_summarized_overflow(&mut self) {
                if let RunState::AfterStep {
                    kind: StepKind::CutOff,
                    summarized_overflow,
                    ..
                } = &mut self.state
                {
                    *summarized_overflow = true;
                }
            }
            fn mark_continued_by_summary(&mut self) {
                if let RunState::AfterStep {
                    kind: StepKind::Answer,
                    answer_run_ended: false,
                    continued_by_summary,
                    ..
                } = &mut self.state
                {
                    *continued_by_summary = true;
                }
            }
            fn record_waiting(&mut self, created: i64, kind: WaitingKind) {
                match &mut self.state {
                    RunState::NoStep {
                        waiting,
                        ended_by_dropped_request,
                    } => {
                        *waiting = true;
                        *ended_by_dropped_request = None;
                    }
                    RunState::AfterStep {
                        ended,
                        last_waiting_at,
                        waiting_before_end,
                        waiting_after_end,
                        answer_run_ended,
                        ..
                    } => {
                        *last_waiting_at = (*last_waiting_at).max(Some(created));
                        match ended {
                            Some(end) if created < *end => *waiting_before_end = true,
                            Some(_) => {
                                *waiting_after_end = true;
                                if kind == WaitingKind::Prompt || !*waiting_before_end {
                                    *answer_run_ended = true;
                                }
                            }
                            None => *waiting_after_end = true,
                        }
                    }
                }
            }
            /// Whether an automatic compaction summary should be restored as its own row rather
            /// than attached to `after_step`: either it belongs to a run started by a waiting
            /// message, or it follows a summarized overflow whose `after_step` slot is already
            /// taken, while an initial `overflow: true` compaction on a cut-off step still
            /// attaches to that step.
            fn restores_auto_as_row(&self, overflow: bool) -> bool {
                match self.state {
                    RunState::NoStep { waiting, .. } => waiting,
                    RunState::AfterStep {
                        kind,
                        waiting_before_end,
                        waiting_after_end,
                        answer_run_ended,
                        summarized_overflow,
                        ..
                    } => match kind {
                        StepKind::ToolCalls => false,
                        StepKind::Answer => answer_run_ended,
                        StepKind::EndedRun => waiting_after_end || waiting_before_end,
                        StepKind::CutOff => {
                            summarized_overflow
                                || (!overflow && (waiting_after_end || waiting_before_end))
                        }
                        StepKind::Unended(_) => waiting_after_end,
                    },
                }
            }
            /// Classifies an asked compaction (`auto: false`) against the current run state.
            fn classify_asked(
                &self,
                parent: &str,
                parent_is_waiting: bool,
                asked_at: i64,
                is_kept: bool,
            ) -> AskedClassification {
                match self.state {
                    RunState::NoStep {
                        waiting,
                        ended_by_dropped_request,
                    } => {
                        if waiting {
                            AskedClassification::Unanswered
                        } else if is_kept && ended_by_dropped_request == Some(parent) {
                            AskedClassification::DuplicateOfDropped
                        } else {
                            AskedClassification::Quiet
                        }
                    }
                    RunState::AfterStep {
                        kind,
                        ended,
                        seen_at,
                        last_waiting_at,
                        waiting_before_end,
                        waiting_after_end,
                        summarized_overflow,
                        continued_by_summary,
                        ..
                    } => match (kind, summarized_overflow) {
                        (StepKind::ToolCalls, _) | (StepKind::CutOff, true) => {
                            let Some(seen) = seen_at else {
                                return AskedClassification::Quiet;
                            };
                            AskedClassification::Continuing {
                                completes: last_waiting_at.is_none_or(|sent| sent < seen),
                            }
                        }
                        (StepKind::CutOff, false) => {
                            if !(waiting_after_end || waiting_before_end) {
                                return AskedClassification::Quiet;
                            }
                            let Some(seen) = seen_at else {
                                return AskedClassification::Quiet;
                            };
                            let has_open_turn =
                                last_waiting_at.is_some_and(|sent| sent >= seen) || asked_at < seen;
                            if ended.is_some_and(|end| seen > end) {
                                AskedClassification::CutOffAfterSummary { has_open_turn }
                            } else if has_open_turn {
                                AskedClassification::Unanswered
                            } else {
                                AskedClassification::Quiet
                            }
                        }
                        (StepKind::Answer, _) => {
                            if waiting_after_end || continued_by_summary {
                                AskedClassification::Unanswered
                            } else if waiting_before_end {
                                AskedClassification::Answered
                            } else {
                                AskedClassification::Quiet
                            }
                        }
                        (StepKind::EndedRun, _) => {
                            if waiting_after_end || (waiting_before_end && parent_is_waiting) {
                                AskedClassification::Unanswered
                            } else {
                                AskedClassification::Quiet
                            }
                        }
                        (StepKind::Unended(UnendedKind::EndedRun), _) => {
                            if waiting_after_end && parent_is_waiting {
                                AskedClassification::Unanswered
                            } else {
                                AskedClassification::Quiet
                            }
                        }
                        (StepKind::Unended(UnendedKind::Answer), _) => {
                            if !waiting_after_end {
                                AskedClassification::Quiet
                            } else if parent_is_waiting {
                                AskedClassification::Unanswered
                            } else {
                                AskedClassification::Answered
                            }
                        }
                        (StepKind::Unended(UnendedKind::NonAnswer), _) => {
                            if !waiting_after_end {
                                return AskedClassification::Quiet;
                            }
                            let Some(seen) = seen_at else {
                                return AskedClassification::Quiet;
                            };
                            if last_waiting_at.is_some_and(|sent| sent >= seen) || asked_at < seen {
                                AskedClassification::Unanswered
                            } else {
                                AskedClassification::Quiet
                            }
                        }
                    },
                }
            }
            /// Whether an automatic compaction belongs directly to the current answer step's run.
            fn restores_answer_summary(&self) -> bool {
                matches!(
                    self.state,
                    RunState::AfterStep {
                        kind: StepKind::Answer,
                        answer_run_ended: false,
                        ..
                    }
                )
            }
            fn auto_step_target(&self) -> Option<AutoStepTarget<'a>> {
                match self.state {
                    RunState::NoStep { .. } => None,
                    RunState::AfterStep {
                        id,
                        step_index,
                        kind,
                        last_waiting_at,
                        waiting_after_end,
                        summarized_overflow,
                        ended_by_summary,
                        ..
                    } => Some(AutoStepTarget {
                        id,
                        step_index,
                        kind,
                        summarized_overflow,
                        has_waiting: last_waiting_at.is_some(),
                        waiting_after_end,
                        ended_by_summary,
                    }),
                }
            }
            fn advance_seen(&mut self, summary_ended: Option<i64>) {
                if let (
                    Some(at),
                    RunState::AfterStep {
                        ended: Some(_),
                        seen_at,
                        waiting_after_end: false,
                        ..
                    },
                ) = (summary_ended, &mut self.state)
                {
                    *seen_at = seen_at.map(|current| current.max(at));
                }
            }
            fn end_run(&mut self, dropped_request: Option<&'a str>) {
                self.state = RunState::NoStep {
                    waiting: false,
                    ended_by_dropped_request: dropped_request,
                };
            }
        }
        let mut by_the_model = BTreeSet::new();
        let mut prompt_ids = BTreeSet::new();
        let mut report_ids = BTreeSet::new();
        let mut subtask_ids = BTreeSet::new();
        let mut turned_down = BTreeSet::new();
        let mut cancelled_subtasks = BTreeSet::new();
        // Whether a message's visible 1.x parts are exclusively a single completed/errored
        // `bash`/`shell` tool call (matching `v1_part` + `assistant()` for 1.x `!command` rows).
        let mut shell_only_tool: BTreeMap<String, bool> = BTreeMap::new();
        // Each compaction request in 1.x's rows, by message id.
        let mut requests: BTreeMap<String, CompactionRequest> = BTreeMap::new();
        for part in self.rows(
            "SELECT message_id, \
             COALESCE(CASE WHEN json_type(data, '$.type') = 'text' THEN data ->> '$.type' END, ''), \
             CASE json_type(data, '$.auto') WHEN 'true' THEN 1 WHEN 'false' THEN 0 END, \
             data ->> '$.overflow' IS 1, \
             data ->> '$.tail_start_id', \
             (data ->> '$.type' = 'text' \
              AND json_type(data, '$.synthetic') IS NOT 'true' \
              AND json_type(data, '$.ignored') IS NOT 'true' \
              AND json_type(data, '$.text') = 'text' \
              AND data ->> '$.text' != '') IS 1, \
             (data ->> '$.type' = 'text' \
              AND json_type(data, '$.synthetic') = 'true' \
              AND json_type(data, '$.text') = 'text' \
              AND data ->> '$.text' GLOB '<task id=*') IS 1, \
             (data ->> '$.type' = 'tool' \
              AND data ->> '$.state.status' = 'error' \
              AND data ->> '$.state.error' IN (?2, ?3)) IS 1, \
             (data ->> '$.type' = 'tool' \
              AND data ->> '$.tool' = 'task' \
              AND data ->> '$.state.status' = 'error' \
              AND data ->> '$.state.error' = ?4) IS 1, \
             (data ->> '$.type' = 'tool' \
              AND data ->> '$.tool' IN ('bash', 'shell') \
              AND json_type(data, '$.callID') = 'text' \
              AND json_type(data, '$.state') = 'object' \
              AND data ->> '$.state.status' IN ('completed', 'error') \
              AND COALESCE(json_type(data, '$.state.output'), 'null') IN ('null', 'text') \
              AND COALESCE(json_type(data, '$.state.error'), 'null') IN ('null', 'text')) IS 1, \
             (COALESCE(CASE WHEN json_type(data, '$.type') = 'text' THEN data ->> '$.type' END, '') \
              NOT IN ( \
                'agent', 'compaction', 'file', 'patch', 'retry', 'snapshot', \
                'step-finish', 'step-start', 'subtask', 'text', 'reasoning' \
              ) \
              OR (data ->> '$.type' IN ('text', 'reasoning') \
                  AND json_type(data, '$.text') = 'text')) IS 1 \
             FROM part \
             WHERE session_id = ?1 AND json_valid(data) \
             AND COALESCE(CASE WHEN json_type(data, '$.type') = 'text' THEN data ->> '$.type' END, '') \
                 NOT IN ('agent', 'patch', 'retry', 'snapshot', 'step-finish') \
             ORDER BY message_id, id",
            params![
                session.id,
                TURNED_DOWN_ERRORS[0],
                TURNED_DOWN_ERRORS[1],
                CANCELLED_SUBTASK_ERROR,
            ],
            |row| {
                Ok(V1PartRow {
                    message: row.get(0)?,
                    kind: row.get(1)?,
                    auto: row.get(2)?,
                    overflow: row.get(3)?,
                    tail_start: row.get_ref(4)?.as_str().ok().map(str::to_owned),
                    is_prompt_text: row.get(5)?,
                    is_report_text: row.get(6)?,
                    is_turned_down: row.get(7)?,
                    is_cancelled_task: row.get(8)?,
                    is_shell_tool: row.get(9)?,
                    is_visible: row.get(10)?,
                })
            },
        )? {
            if part.is_visible {
                shell_only_tool
                    .entry(part.message.clone())
                    .and_modify(|only_shell| *only_shell = false)
                    .or_insert(part.is_shell_tool);
            }
            match part.kind.as_str() {
                "step-start" => {
                    by_the_model.insert(part.message);
                }
                "compaction" => {
                    // Match `V1Message::new`, which keeps the first compaction part.
                    if let std::collections::btree_map::Entry::Vacant(slot) =
                        requests.entry(part.message.clone())
                    {
                        slot.insert(CompactionRequest {
                            kind: CompactionKind::from_flags(part.auto, part.overflow),
                            tail_start: part.tail_start,
                        });
                    }
                }
                "file" => {
                    prompt_ids.insert(part.message);
                }
                "subtask" => {
                    subtask_ids.insert(part.message);
                }
                "tool" => {
                    if part.is_cancelled_task {
                        cancelled_subtasks.insert(part.message);
                    } else if part.is_turned_down {
                        turned_down.insert(part.message);
                    }
                }
                _ if part.is_prompt_text => {
                    prompt_ids.insert(part.message);
                }
                _ if part.is_report_text => {
                    report_ids.insert(part.message);
                }
                _ => {}
            }
        }

        // In the order opencode runs them, so that the step a request follows comes before it.
        // A message was last updated when its row or any of its parts was, as in `messages`.
        let messages = self.rows(
            "SELECT id, time_created, MAX(time_updated, COALESCE(parts_updated, 0)), \
             data ->> '$.time.completed', \
             data ->> '$.role' IS 'assistant', data ->> '$.role' IS 'user', \
             json_type(data, '$.summary') IS 'true', \
             CASE WHEN json_type(data, '$.summary') IS 'true' THEN data ->> '$.parentID' END, \
             data ->> '$.finish', data -> '$.error' \
             FROM message LEFT JOIN ( \
                 SELECT message_id, MAX(time_updated) AS parts_updated \
                 FROM part WHERE session_id = ?1 GROUP BY message_id \
             ) ON message_id = id \
             WHERE session_id = ?1 AND json_valid(data) ORDER BY time_created, id",
            params![session.id],
            |row| {
                // What isn't a time leaves 2.x's date to stand.
                let ended = row.get_ref(3)?.as_i64().ok();
                let is_summary: bool = row.get(6)?;
                let summary_parent = row.get_ref(7)?.as_str().ok().map(str::to_owned);
                let finish = row.get_ref(8)?.as_str().ok().map(str::to_owned);
                // An error of JSON's `null` is none.
                let error = row
                    .get::<_, Option<String>>(9)?
                    .filter(|error| error != "null");
                let has_error = error.is_some();
                let error = error
                    .and_then(|error| serde_json::from_str::<V1Error>(&error).ok())
                    .map(Failure::from);
                Ok(V1MessageRow {
                    id: row.get(0)?,
                    created: row.get(1)?,
                    updated: row.get(2)?,
                    ended,
                    is_step: row.get(4)?,
                    is_user: row.get(5)?,
                    is_summary,
                    summary_parent,
                    finish,
                    has_error,
                    error,
                })
            },
        )?;
        // A revert, committed or staged, takes back every message from there on.
        let live_len = messages
            .iter()
            .position(|message| {
                [reverted_from, session.revert.as_deref()].contains(&Some(message.id.as_str()))
            })
            .unwrap_or(messages.len());
        let live = &messages[..live_len];
        let v1_messages: Vec<V1Message> = live
            .iter()
            .map(|message| {
                let kind = if message.is_user {
                    V1Kind::User {
                        request: requests.remove(&message.id),
                    }
                } else {
                    V1Kind::Step {
                        has_finish: message.finish.is_some(),
                        summary_on: message.summary_parent.clone(),
                    }
                };
                V1Message {
                    id: message.id.clone(),
                    created: message.created,
                    kind,
                }
            })
            .collect();

        // Mirror `open_turn_at_compaction` for steps whose run goes on after their tool calls, for
        // asked summaries after a summarized overflow compaction, and for cut-off steps whose
        // `seen_at` was advanced by an earlier written summary. 2.6.7 drops only the first summary
        // whose `parentID` is a compaction request; restore it as a synthetic `MessageRow` at its
        // original `(created, id)` position when such a dropped asked-compaction summary ends the
        // run or is unwritten (including without `time.completed`) on an unanswered Turn, when an
        // automatic compaction's summary after a `tool-calls` step has no `time.completed`, when an
        // automatic compaction stopped the run of a step that a prompt or report came after, when
        // an automatic compaction's summary after an answer (with no call turned down and no later
        // prompt, waking report, or asked compaction ending its run) wrote no summary or wrote a
        // non-overflow summary, or when a
        // later run runs an asked compaction or an unwritten automatic compaction before its first
        // step. Every other summary stays in `session_message`, records its `V1Summary` metadata,
        // and carries an `AskedSummaryOutcome` when applicable.
        let mut after_step = BTreeMap::new();
        let mut asked_summaries = BTreeMap::new();
        let mut summaries = BTreeMap::new();
        let mut dropped_summaries = Vec::new();
        let mut tracker = V1RunTracker::new();
        fn mark_overflow_explained(
            after_step: &mut BTreeMap<String, Compaction>,
            id: &str,
        ) -> bool {
            match after_step.entry(id.to_owned()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(Compaction::OverflowExplained);
                    true
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => match slot.get_mut() {
                    Compaction::Stopped {
                        error: None,
                        overflow_explained,
                        ..
                    } => {
                        *overflow_explained = true;
                        true
                    }
                    _ => false,
                },
            }
        }
        for (index, message) in live.iter().enumerate() {
            if message.is_step {
                if !message.is_summary {
                    // A 1.x `!command` decodes as `Body::Shell` outside any Turn, which `look_back`
                    // skips completely.
                    let is_shell = !by_the_model.contains(&message.id)
                        && message.ended.is_some()
                        && message.finish.is_none()
                        && !message.has_error
                        && shell_only_tool.get(&message.id).copied().unwrap_or(false);
                    if is_shell {
                        continue;
                    }
                    let step_kind = message.step_kind(
                        cancelled_subtasks.contains(&message.id),
                        turned_down.contains(&message.id),
                    );
                    let updated = row_updated
                        .get(&message.id)
                        .copied()
                        .unwrap_or(message.updated);
                    tracker.record_step(
                        message.id.as_str(),
                        index,
                        step_kind,
                        message.ended,
                        updated,
                    );
                    continue;
                }
                let wrote_summary = message.finish.is_some() && !message.has_error;
                let stops_at =
                    summary_end(message.finish.as_deref(), message.has_error, message.ended);
                let request = message.summary_parent.as_deref().and_then(|parent| {
                    let (requesting, request) = compaction_request(&v1_messages[..index], parent)?;
                    Some((parent, requesting, request.kind))
                });
                let non_overflow_auto = matches!(
                    request,
                    Some((_, _, CompactionKind::Auto { overflow: false }))
                );
                // The request of the automatic compaction that this is the summary step of, and
                // whether it was for an overflow. 1.x can take one on a later message than its
                // request. If a summary step already followed the request, such a step does the
                // compaction again, which says nothing about the step before the request.
                let auto_request = match request {
                    Some((parent, requesting, CompactionKind::Auto { overflow }))
                        if parent == requesting.id
                            || !v1_messages[..index]
                                .iter()
                                .skip_while(|prior| prior.id != requesting.id)
                                .any(|prior| prior.summary_on().is_some()) =>
                    {
                        Some((requesting.id.as_str(), overflow))
                    }
                    _ => None,
                };
                let asked_meta = match request {
                    Some((parent, requesting, CompactionKind::Asked)) => Some(AskedSummaryMeta {
                        v1_index: index,
                        parent: parent.to_owned(),
                        asked_at: requesting.created,
                        stops_at,
                    }),
                    _ => None,
                };
                let asked = asked_meta.as_ref().map(|asked| asked.asked_at);
                summaries.insert(
                    message.id.clone(),
                    V1Summary {
                        wrote_summary,
                        non_overflow_auto,
                        finish: message.finish.clone(),
                        error: message.error.clone(),
                        asked: asked_meta,
                    },
                );
                let is_kept = kept.contains(&message.id);
                let summary_updated = row_updated
                    .get(&message.id)
                    .copied()
                    .unwrap_or(message.updated);
                if let Some((parent, asked)) = message.summary_parent.as_deref().zip(asked) {
                    let dropped_parent = (!is_kept && message.ended.is_some()).then_some(parent);
                    let parent_is_waiting = tracker.step_index().is_some_and(|step_index| {
                        (prompt_ids.contains(parent)
                            || report_ids.contains(parent)
                            || subtask_ids.contains(parent))
                            && v1_messages[step_index + 1..index]
                                .iter()
                                .any(|prior| prior.id == parent && prior.is_user())
                    });
                    let classification =
                        tracker.classify_asked(parent, parent_is_waiting, asked, is_kept);
                    let mut record_precomputed = |completes: bool| match stops_at {
                        Some(at) if went_on_to_answer(&v1_messages, index, parent, at) => {
                            tracker.advance_seen(Some(at));
                            if is_kept {
                                asked_summaries.insert(
                                    message.id.clone(),
                                    AskedSummaryOutcome::SummaryInRun { ended_at: at },
                                );
                            }
                        }
                        Some(_) => {
                            asked_summaries.insert(
                                message.id.clone(),
                                AskedSummaryOutcome::CompactionEnd { completes },
                            );
                            if !is_kept {
                                dropped_summaries.push(message.as_dropped_row());
                            }
                            tracker.end_run(dropped_parent);
                        }
                        // Match `AskedSummary::read` -> `v1_body`: a summary with `finish` and
                        // no error (even `"unknown"` or `"tool-calls"`) doesn't stop the run;
                        // one without `completed` is `Body::Quiet` and skipped by `look_back`.
                        None if wrote_summary => {
                            tracker.advance_seen(message.ended);
                            if is_kept {
                                let outcome = message
                                    .ended
                                    .map_or(AskedSummaryOutcome::Quiet, |ended_at| {
                                        AskedSummaryOutcome::SummaryInRun { ended_at }
                                    });
                                asked_summaries.insert(message.id.clone(), outcome);
                            }
                        }
                        None => {
                            asked_summaries
                                .insert(message.id.clone(), AskedSummaryOutcome::Unwritten);
                            if !is_kept {
                                dropped_summaries.push(message.as_dropped_row());
                            }
                            tracker.record_summary_step(message, index, summary_updated);
                        }
                    };
                    match classification {
                        AskedClassification::Continuing { completes } => {
                            record_precomputed(completes);
                        }
                        AskedClassification::Unanswered => {
                            if !wrote_summary {
                                if !is_kept {
                                    dropped_summaries.push(message.as_dropped_row());
                                }
                                tracker.record_summary_step(message, index, summary_updated);
                            } else if stops_at.is_some_and(|at| {
                                !went_on_to_answer(&v1_messages, index, parent, at)
                            }) {
                                if !is_kept {
                                    dropped_summaries.push(message.as_dropped_row());
                                }
                                tracker.end_run(dropped_parent);
                            } else {
                                tracker.advance_seen(message.ended);
                            }
                        }
                        AskedClassification::Answered => {
                            if message.ended.is_some_and(|at| {
                                !went_on_to_answer(&v1_messages, index, parent, at)
                            }) {
                                if !is_kept {
                                    dropped_summaries.push(message.as_dropped_row());
                                }
                                tracker.end_run(dropped_parent);
                            }
                        }
                        AskedClassification::CutOffAfterSummary { has_open_turn } => {
                            if !has_open_turn {
                                if is_kept {
                                    asked_summaries
                                        .insert(message.id.clone(), AskedSummaryOutcome::Quiet);
                                }
                            } else {
                                let completes = false;
                                record_precomputed(completes);
                            }
                        }
                        AskedClassification::DuplicateOfDropped => {
                            asked_summaries
                                .insert(message.id.clone(), AskedSummaryOutcome::DuplicateSummary);
                        }
                        AskedClassification::Quiet => {}
                    }
                } else if let Some((request_id, overflow)) = auto_request {
                    if tracker.restores_auto_as_row(overflow) {
                        if wrote_summary {
                            tracker.advance_seen(message.ended);
                        } else {
                            if !is_kept {
                                dropped_summaries.push(message.as_dropped_row());
                            }
                            tracker.record_summary_step(message, index, summary_updated);
                        }
                        continue;
                    }
                    let Some(target) = tracker.auto_step_target() else {
                        if !wrote_summary && is_kept {
                            tracker.record_summary_step(message, index, summary_updated);
                        }
                        continue;
                    };
                    let overflow_after_target = overflow
                        && v1_messages[target.step_index + 1..index]
                            .iter()
                            .any(|prior| prior.id == request_id);
                    if wrote_summary {
                        if overflow_after_target
                            && target.kind == StepKind::CutOff
                            && mark_overflow_explained(&mut after_step, target.id)
                        {
                            tracker.mark_summarized_overflow();
                        } else if non_overflow_auto
                            && message.ended.is_some()
                            && tracker.restores_answer_summary()
                        {
                            if !is_kept {
                                dropped_summaries.push(message.as_dropped_row());
                            }
                            tracker.mark_continued_by_summary();
                        }
                        tracker.advance_seen(message.ended);
                    } else if tracker.restores_answer_summary() {
                        if !is_kept {
                            dropped_summaries.push(message.as_dropped_row());
                        }
                        tracker.record_summary_step(message, index, summary_updated);
                    } else if is_kept {
                        if overflow_after_target && target.kind == StepKind::CutOff {
                            mark_overflow_explained(&mut after_step, target.id);
                        }
                        tracker.record_summary_step(message, index, summary_updated);
                    } else if let Some(at) = message.ended
                        && target.matches_stopped(overflow)
                    {
                        if !target.has_waiting
                            && let std::collections::btree_map::Entry::Vacant(slot) =
                                after_step.entry(target.id.to_owned())
                        {
                            slot.insert(Compaction::Stopped {
                                overflow,
                                at,
                                error: message.error.clone(),
                                overflow_explained: false,
                            });
                            tracker.stop_step(index, at, message.error.is_some());
                        } else {
                            // Either a prompt or report came after the step, or an earlier stopped
                            // compaction already took its slot, so restore this summary step at
                            // its own place instead of folding it into the step before.
                            if overflow_after_target {
                                mark_overflow_explained(&mut after_step, target.id);
                            }
                            dropped_summaries.push(message.as_dropped_row());
                            tracker.record_summary_step(message, index, summary_updated);
                        }
                    } else if target.ended_by_summary
                        || message.ended.is_none()
                            && !overflow
                            && target.kind == StepKind::ToolCalls
                        // opencode died during an overflow compaction after a cut-off step that a
                        // prompt or report followed: 1.x lets the compaction explain the overflow,
                        // so that message joins the Turn and the unended summary ends it later.
                        || message.ended.is_none()
                            && overflow_after_target
                            && target.kind == StepKind::CutOff
                            && target.waiting_after_end
                    {
                        if overflow_after_target && target.kind == StepKind::CutOff {
                            mark_overflow_explained(&mut after_step, target.id);
                        }
                        dropped_summaries.push(message.as_dropped_row());
                        tracker.record_summary_step(message, index, summary_updated);
                    }
                } else if wrote_summary {
                    if non_overflow_auto && message.ended.is_some() {
                        tracker.mark_continued_by_summary();
                    }
                    tracker.advance_seen(message.ended);
                } else if is_kept {
                    tracker.record_summary_step(message, index, summary_updated);
                }
            } else if message.is_user {
                // Match `v1_body` precedence: text/file prompt > task report > subtask command.
                if prompt_ids.contains(&message.id) {
                    tracker.record_waiting(message.created, WaitingKind::Prompt);
                } else if report_ids.contains(&message.id) {
                    tracker.record_waiting(message.created, WaitingKind::Report);
                } else if subtask_ids.contains(&message.id) {
                    tracker.record_waiting(message.created, WaitingKind::Prompt);
                }
            }
        }

        let rows = messages
            .iter()
            .map(|message| {
                let row = V1Row {
                    ended: message.ended,
                    by_the_model: by_the_model.contains(&message.id),
                    compaction: after_step.remove(&message.id),
                    asked_outcome: asked_summaries.remove(&message.id),
                    summary: summaries.remove(&message.id),
                };
                (message.id.clone(), row)
            })
            .collect();
        Ok(V1History {
            rows,
            dropped_summaries,
            v1_messages,
        })
    }

    fn parts(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<BTreeMap<String, Parts>, ReaderError> {
        let mut parts_of: BTreeMap<String, Parts> = BTreeMap::new();
        for (message, created, updated, data) in self.rows(sql, params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })? {
            let (latest, parts) = parts_of.entry(message).or_default();
            *latest = (*latest).max(updated);
            parts.push(PartRow { created, data });
        }
        Ok(parts_of)
    }

    /// What only 1.x's rows hold of an imported session's history. `imported` is what 2.x's table
    /// holds. 2.x's import drops a message that holds only a subtask, as a command such as
    /// `/review` sends it, and the step that called `task` for it.
    ///
    /// 2.x's revert deletes its own rows and leaves 1.x's. It takes all of a session from one
    /// message on, so a row counts as dropped by the import only if 2.x still has the message
    /// before it that the import keeps, if there is one. One that the import keeps and 2.x no
    /// longer has shows where the revert started.
    fn only_in_v1(
        &self,
        session: &Session,
        imported: &[MessageRow],
    ) -> Result<OnlyInV1, ReaderError> {
        if !self.has_v1 {
            return Ok(OnlyInV1::default());
        }
        let mut commands = BTreeSet::new();
        let mut compactions = BTreeSet::new();
        for (message, kind) in self.rows(
            "SELECT message_id, data ->> '$.type' FROM part WHERE session_id = ?1 \
             AND CASE WHEN json_valid(data) THEN data ->> '$.type' END \
             IN ('subtask', 'compaction')",
            params![session.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )? {
            if kind == "subtask" {
                commands.insert(message);
            } else {
                compactions.insert(message);
            }
        }

        let ids = Value::from_iter(commands.iter().cloned()).to_string();
        let mut parts_of = self.parts(
            "SELECT message_id, time_created, time_updated, data FROM part WHERE session_id = ?1 \
             AND message_id IN (SELECT id FROM message WHERE session_id = ?1 AND (\
             id IN (SELECT value FROM json_each(?2)) OR \
             CASE WHEN json_valid(data) THEN data ->> '$.parentID' END \
             IN (SELECT value FROM json_each(?2)))) ORDER BY message_id, id",
            params![session.id, ids],
        )?;
        let rows = self.rows(
            "SELECT id, time_created, time_updated, data FROM message \
             WHERE session_id = ?1 ORDER BY time_created, id",
            params![session.id],
            |row| {
                Ok(MessageRow {
                    id: row.get(0)?,
                    seq: DROPPED_SEQ,
                    created: row.get(1)?,
                    updated: row.get(2)?,
                    data: row.get(3)?,
                    kind: None,
                })
            },
        )?;

        let kept: BTreeSet<&str> = imported.iter().map(|row| row.id.as_str()).collect();
        let mut dropped = Vec::new();
        // The first message so far that the import keeps and 2.x has lost, with none after it that
        // 2.x still has. No revert can start at a dropped row.
        let mut reverted_from = None;
        for row in rows {
            // The import skips what it can't read.
            let data: Value = serde_json::from_str(&row.data).unwrap_or_default();
            let parts = parts_of.get(&row.id).map(|(_, parts)| parts.as_slice());
            if is_dropped(&row.id, &data, parts.unwrap_or_default(), &commands) {
                if reverted_from.is_none() {
                    let (updated, mut parts) = parts_of.remove(&row.id).unwrap_or_default();
                    parts.retain(|part| serde_json::from_str::<Value>(&part.data).is_ok());
                    dropped.push((row, (updated, parts)));
                }
                continue;
            }
            if kept.contains(row.id.as_str()) {
                reverted_from = None;
                continue;
            }
            // A row that the import never made says nothing of a revert: one for a message it
            // can't read, for a compaction's summary, or for a request whose compaction failed.
            let never_made =
                data.is_null() || data["summary"] == true || compactions.contains(&row.id);
            if !never_made && reverted_from.is_none() {
                reverted_from = Some(row);
            }
        }
        Ok(OnlyInV1 {
            dropped,
            reverted_from,
        })
    }

    /// The place of a message in its 2.x session, if the session still has it.
    pub(super) fn seq(&self, session: &str, message: &str) -> Result<Option<i64>, ReaderError> {
        let found = self.rows(
            "SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2",
            params![session, message],
            |row| row.get(0),
        )?;
        Ok(found.first().copied())
    }

    /// The places of a 2.x session's messages up to `last`.
    pub(super) fn seqs_through(
        &self,
        session: &str,
        last: i64,
    ) -> Result<BTreeSet<i64>, ReaderError> {
        let found = self.rows(
            "SELECT seq FROM session_message WHERE session_id = ?1 AND seq <= ?2",
            params![session, last],
            |row| row.get(0),
        )?;
        Ok(found.into_iter().collect())
    }

    /// When a message was made, if its session still has it.
    pub(super) fn created(
        &self,
        session: &Session,
        message: &str,
    ) -> Result<Option<i64>, ReaderError> {
        let sql = if session.is_v1 {
            "SELECT time_created FROM message WHERE session_id = ?1 AND id = ?2"
        } else {
            "SELECT time_created FROM session_message WHERE session_id = ?1 AND id = ?2"
        };
        let found = self.rows(sql, params![session.id, message], |row| row.get(0))?;
        Ok(found.first().copied())
    }
}

fn rows<T>(
    connection: &Connection,
    path: &Path,
    sql: &str,
    params: impl rusqlite::Params,
    decode: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, ReaderError> {
    let failed = |error| match error {
        // The file reads fine, but a column holds something else than the reader decodes.
        rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::Utf8Error(..) => undecodable(error.to_string()),
        error => io_error(path, io::Error::other(error)),
    };
    let mut statement = connection.prepare(sql).map_err(failed)?;
    let rows = statement
        .query_map(params, |row| decode(row))
        .map_err(failed)?;
    rows.collect::<rusqlite::Result<_>>().map_err(failed)
}

/// Whether a title is the one 1.x gives a session before it has a real one.
fn is_placeholder(title: &str) -> bool {
    title.is_empty()
        || ["New session - ", "Child session - "].iter().any(|prefix| {
            title
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
        })
}

#[derive(Deserialize)]
struct Boundary {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "messageID")]
    message_id: String,
}

#[derive(Deserialize)]
struct Revert {
    #[serde(rename = "messageID")]
    message_id: String,
}

/// Whether 2.x's import leaves a 1.x message out for being part of a command that runs a
/// Subagent. `commands` are the messages that hold a subtask. Such a message keeps its row if it
/// also holds text that isn't ignored, a file, an agent or a compaction request.
fn is_dropped(id: &str, data: &Value, parts: &[PartRow], commands: &BTreeSet<String>) -> bool {
    let mut parts = parts
        .iter()
        .filter_map(|part| serde_json::from_str::<Value>(&part.data).ok());
    match data["role"].as_str() {
        Some("user") => {
            commands.contains(id)
                && !parts.any(|part| match part["type"].as_str() {
                    Some("text") => part["ignored"] != true,
                    Some("compaction" | "file" | "agent") => true,
                    _ => false,
                })
        }
        Some("assistant") => {
            data["parentID"]
                .as_str()
                .is_some_and(|parent| commands.contains(parent))
                && parts.any(|part| part["type"] == "tool" && part["tool"] == "task")
        }
        _ => false,
    }
}

/// Whether the messages before a 1.x summary step end in a step whose `asked_outcome` `v1_rows`
/// precomputed because dropped summaries or overflow markers affect `seen`: a `tool-calls` step,
/// a summarized overflow step, or a cut-off step.
fn step_uses_asked_outcome(before: &[Message]) -> bool {
    before
        .iter()
        .rev()
        .find_map(|message| match &message.body {
            Body::Assistant(step) => Some(
                step.goes_on_after_its_calls()
                    || matches!(step.v1_end, Some(V1End::Recorded))
                        && step.turned_down_at.is_none()
                        && step.ended_without_a_reason(),
            ),
            Body::Idle(_) | Body::CompactionEnd { .. } => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// When a 1.x summary step ended, if it wrote its summary. Not if it finished to call a tool or
/// for an unknown reason, as opencode then goes on.
fn run_end_after_summary(data: &Value) -> Option<i64> {
    summary_end(
        data["finish"].as_str(),
        !data["error"].is_null(),
        completed_at(data),
    )
}

fn summary_end(finish: Option<&str>, has_error: bool, completed_at: Option<i64>) -> Option<i64> {
    let finish = finish?;
    let stops = !has_error && !["tool-calls", "unknown"].contains(&finish);
    completed_at.filter(|_| stops)
}

/// Marks the steps of a 1.x session that were cut off. A step that overflowed the context is
/// stored the same way, and only the compaction that follows it tells it apart.
fn mark_cut_off(messages: &mut [Message]) {
    let mut overflowed = false;
    for message in messages.iter_mut().rev() {
        match &mut message.body {
            Body::OverflowCompaction => overflowed = true,
            Body::Assistant(step) => {
                step.cut_off = !std::mem::take(&mut overflowed) && step.ended_without_a_reason();
            }
            _ => {}
        }
    }
}

/// `data` as `T`, or the body that reports it as unknown.
fn decode<T: DeserializeOwned>(kind: &str, data: &Value) -> Result<T, Body> {
    T::deserialize(data).map_err(|_| Body::Unknown {
        wire_type: Some(kind.to_owned()),
        raw: data.clone(),
    })
}

fn wire_type(value: &Value) -> Option<String> {
    value["type"].as_str().map(str::to_owned)
}

/// The blocks of a user message: its text, and its files as opencode keeps them.
fn content(text: String, files: Vec<Value>, strip_instructions: bool) -> Body {
    let mut content = Vec::new();
    let stripped = if strip_instructions {
        instructions::strip_prompt_block_str(&text)
    } else {
        text.as_str()
    };
    if !stripped.is_empty() {
        content.push(ContentBlock::text(stripped));
    }
    for file in files {
        let attachment = match file["mime"].as_str().map(str::to_owned) {
            Some(mime) => Attachment::native_with_media_type(mime, file),
            None => Attachment::native(file),
        };
        content.push(ContentBlock::attachment(attachment));
    }
    if content.is_empty() {
        Body::Quiet
    } else {
        Body::User(content)
    }
}

/// The Subagent session a call of the `subagent` tool (1.x's `task`) names in its metadata.
fn child(name: &str, metadata: &Value) -> Option<Child> {
    if !["subagent", "task"].contains(&name) {
        return None;
    }
    let id = metadata["sessionID"]
        .as_str()
        .or_else(|| metadata["sessionId"].as_str());
    // 1.x marks a background call, and 2.x says that its Subagent runs.
    let in_background = metadata["background"] == true || metadata["status"] == "running";
    id.map(|id| Child {
        id: id.to_owned(),
        waited_for: !in_background,
    })
}

/// When an assistant message, of either layout, records that it ended.
fn completed_at(data: &Value) -> Option<i64> {
    data["time"]["completed"].as_i64()
}

/// The body of an assistant message: a step of the model's answer, or a command the user ran.
/// 1.x stores a `!command` as a step that completed with neither `finish` nor `error` and holds
/// only the shell call, and 2.x imports it in that shape. It reads as a 2.x shell command does,
/// outside any Turn. A 1.x step of the model's can be left in that shape too, but it starts with
/// `step-start`, which `by_the_model` says of its row or, once imported, of the row 1.x keeps.
fn assistant(step: Assistant, by_the_model: bool) -> Body {
    if !by_the_model
        && step.ended_without_a_reason()
        && let [Part::Tool(tool)] = step.parts.as_slice()
        && ["bash", "shell"].contains(&tool.name.as_str())
    {
        let result = match &tool.state {
            ToolState::Completed(output) => Some((output, true)),
            ToolState::Failed(error) => Some((error, false)),
            ToolState::Open => None,
        };
        if let Some((output, succeeded)) = result {
            return Body::Shell(Shell {
                id: tool.call_id.clone(),
                command: tool.input["command"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                output: Some(output.clone()),
                succeeded: Some(succeeded),
            });
        }
    }
    Body::Assistant(step)
}

/// Whether text that opencode added, a part or a row, is how 1.x words the report of its `task`
/// tool.
fn is_task_report(added: &Value) -> bool {
    added["text"]
        .as_str()
        .is_some_and(|text| text.starts_with("<task id="))
}

/// Decodes an imported 1.x `summary: true` assistant step directly from 1.x's row, matching
/// `v1_body`: a written summary tells nothing of its own, while an unwritten one stays a step
/// of the Turn for its outcome with none of its parts or inline `content`.
fn imported_summary_body(v1_row: &V1Row, summary: &V1Summary) -> Body {
    if summary.wrote_summary {
        return v1_row
            .ended
            .map_or(Body::Quiet, |ended_at| Body::SummaryInRun {
                ended_at,
                non_overflow_auto: summary.non_overflow_auto,
            });
    }
    let mut step = Assistant {
        parts: Vec::new(),
        completed_at: v1_row.ended,
        finish: summary.finish.clone(),
        error: summary.error.clone(),
        turned_down_at: None,
        imported_stop: None,
        cut_off: false,
        v1_end: Some(V1End::of(v1_row.ended)),
    };
    // Match `v2_body`: an end in 1.x's row dates the imported stop; without one, `cut_off` and
    // `imported_stop` stay unset even if 2.x filled `time.completed` from `time_updated`.
    if v1_row.ended.is_some() {
        step.stop_as_1x_did(v1_row);
    }
    Body::Assistant(step)
}

fn v2_body(
    kind: String,
    data: Value,
    parts: Vec<Value>,
    v1_row: Option<&V1Row>,
    strip_instructions: bool,
) -> Body {
    #[derive(Deserialize)]
    struct User {
        text: String,
        #[serde(default)]
        files: Vec<Value>,
    }
    #[derive(Deserialize)]
    struct Step {
        /// Where the parts were before 2.3 gave them a table.
        #[serde(default)]
        content: Vec<Value>,
        finish: Option<String>,
        error: Option<Error>,
    }
    #[derive(Deserialize)]
    struct Error {
        #[serde(rename = "type")]
        kind: String,
        message: String,
    }
    #[derive(Deserialize)]
    struct ModelSwitched {
        model: Model,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
        #[serde(rename = "providerID")]
        provider_id: String,
        variant: Option<String>,
    }
    #[derive(Deserialize)]
    struct Command {
        #[serde(rename = "shellID")]
        shell_id: String,
        command: String,
        status: String,
        exit: Option<i64>,
        output: Option<Output>,
    }
    #[derive(Deserialize)]
    struct Output {
        output: String,
    }
    #[derive(Deserialize)]
    struct Idle {
        outcome: String,
        error: Option<Error>,
    }

    let body = || -> Result<Body, Body> {
        Ok(match kind.as_str() {
            "user" => {
                let user: User = decode(&kind, &data)?;
                content(user.text, user.files, strip_instructions)
            }
            "assistant" => {
                let step: Step = decode(&kind, &data)?;
                let parts: Vec<Part> = parts.into_iter().chain(step.content).map(v2_part).collect();
                // A step 2.x imported from 1.x keeps its own error and its calls', and no marker
                // ends its Turn.
                let turned_down_at = turned_down_at(&data, &parts);
                let v1_end = v1_row.map(|row| V1End::of(row.ended));
                let mut step = Assistant {
                    turned_down_at,
                    imported_stop: None,
                    cut_off: false,
                    v1_end,
                    parts,
                    completed_at: completed_at(&data),
                    finish: step.finish,
                    error: step.error.map(|error| Failure {
                        aborted: error.kind == "aborted",
                        message: error.message,
                    }),
                };
                // An end in 1.x's row shows that a step was imported, whatever stopped it. Without
                // one, an error may be 2.x's own: it fails a step that it stops, also for a dismissed
                // question, for which it keeps 1.x's words, and then writes a marker.
                if let Some(row) = v1_row
                    && row.ended.is_some()
                {
                    step.stop_as_1x_did(row);
                } else if turned_down_at.is_some() && step.error.is_none() {
                    step.imported_stop = Some(ImportedStop::ByCall);
                }
                assistant(step, v1_row.is_some_and(|row| row.by_the_model))
            }
            "shell" => {
                let command: Command = decode(&kind, &data)?;
                Body::Shell(Shell {
                    succeeded: (command.status != "running")
                        .then(|| command.status == "exited" && command.exit == Some(0)),
                    id: command.shell_id,
                    command: command.command,
                    output: command.output.map(|output| output.output),
                })
            }
            "model-switched" => {
                let ModelSwitched { model } = decode(&kind, &data)?;
                Body::ModelSwitched {
                    model: format!("{}/{}", model.provider_id, model.id),
                    effort: model.variant.filter(|variant| variant != "default"),
                }
            }
            "idle" => {
                let idle: Idle = decode(&kind, &data)?;
                Body::Idle(match idle.outcome.as_str() {
                    "succeeded" => TurnOutcome::Completed,
                    "interrupted" => TurnOutcome::Interrupted,
                    _ => TurnOutcome::Failed {
                        error: idle.error.map(|error| error.message).unwrap_or_default(),
                    },
                })
            }
            // How 2.x's import keeps a 1.x report. 2.x words its own otherwise. The import also
            // puts the added text of a prompt in such a row, after the prompt's, where a report
            // splits nothing.
            "synthetic" if is_task_report(&data) => Body::Report,
            // Written by opencode itself, or about its own settings.
            "agent-switched" | "compaction" | "location-switched" | "skill" | "synthetic"
            | "system" => Body::Quiet,
            _ => Body::Unknown {
                wire_type: Some(kind.clone()),
                raw: data.clone(),
            },
        })
    };
    body().unwrap_or_else(|unknown| unknown)
}

fn v2_part(part: Value) -> Part {
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    #[expect(clippy::large_enum_variant, reason = "it is taken apart at once")]
    enum Wire {
        Text {
            text: String,
        },
        Reasoning {
            text: String,
        },
        Tool {
            id: String,
            name: String,
            state: State,
            #[serde(default)]
            time: Value,
        },
    }
    #[derive(Deserialize)]
    struct State {
        status: String,
        /// Text while the call's input is still streaming.
        #[serde(default)]
        input: Value,
        #[serde(default)]
        content: Vec<Value>,
        #[serde(default)]
        metadata: Value,
        error: Option<Error>,
    }
    #[derive(Deserialize)]
    struct Error {
        message: String,
    }

    match Wire::deserialize(&part) {
        Ok(Wire::Text { text }) => Part::Text(text),
        Ok(Wire::Reasoning { text }) => Part::Reasoning(text),
        Ok(Wire::Tool {
            id,
            name,
            state,
            time,
        }) => Part::Tool(Tool {
            child: child(&name, &state.metadata),
            started: None,
            ended: time["completed"].as_i64(),
            call_id: id,
            name,
            state: match state.status.as_str() {
                "completed" => {
                    let texts: Vec<&str> = state
                        .content
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .collect();
                    ToolState::Completed(texts.join("\n"))
                }
                "error" => {
                    ToolState::Failed(state.error.map(|error| error.message).unwrap_or_default())
                }
                _ => ToolState::Open,
            },
            input: state.input,
        }),
        Err(_) => Part::Unknown {
            wire_type: wire_type(&part),
            raw: part,
        },
    }
}

/// The error 1.x records on a step.
#[derive(Deserialize)]
struct V1Error {
    name: String,
    #[serde(default)]
    data: Value,
}

impl From<V1Error> for Failure {
    fn from(error: V1Error) -> Self {
        Self {
            aborted: error.name == "MessageAbortedError",
            message: error.data["message"]
                .as_str()
                .map_or(error.name, str::to_owned),
        }
    }
}

fn v1_body(
    data: Value,
    parts: Vec<PartRow<Value>>,
    non_overflow_auto: bool,
    strip_instructions: bool,
) -> Body {
    #[derive(Deserialize)]
    struct Step {
        finish: Option<String>,
        error: Option<V1Error>,
        /// Set on a compaction's summary step, whether or not it wrote the summary.
        #[serde(default)]
        summary: bool,
    }

    match data["role"].as_str() {
        Some("user") => {
            let mut texts = Vec::new();
            let mut files = Vec::new();
            let mut is_report = false;
            let mut is_subtask = false;
            let mut is_overflow = false;
            let mut is_manual_compaction = false;
            for part in &parts {
                let part = &part.data;
                // opencode adds text of its own to a prompt, such as the files it names.
                let added = part["synthetic"] == true || part["ignored"] == true;
                match part["type"].as_str() {
                    Some("text") if !added => texts.extend(part["text"].as_str()),
                    Some("file") => files.push(part.clone()),
                    Some("text") if part["synthetic"] == true => is_report |= is_task_report(part),
                    Some("subtask") => is_subtask = true,
                    Some("compaction") => {
                        is_overflow |= part["overflow"] == true;
                        is_manual_compaction |= part["auto"] == false;
                    }
                    _ => {}
                }
            }
            match content(texts.join("\n"), files, strip_instructions) {
                Body::Quiet if is_report => Body::Report,
                Body::Quiet if is_subtask => Body::Subtask,
                Body::Quiet if is_overflow => Body::OverflowCompaction,
                Body::Quiet if is_manual_compaction => Body::ManualCompaction,
                body => body,
            }
        }
        Some("assistant") => match decode::<Step>("assistant", &data) {
            // A compaction that wrote its summary, which is no part of the answer.
            Ok(Step {
                summary: true,
                finish: Some(_),
                error: None,
            }) => completed_at(&data).map_or(Body::Quiet, |ended_at| Body::SummaryInRun {
                ended_at,
                non_overflow_auto,
            }),
            Ok(step) => {
                // A summary step without one is a step of the Turn all the same: it says how the
                // run ended, or that it still goes on. What it wrote isn't told.
                let parts = if step.summary { Vec::new() } else { parts };
                // Looked for before the parts are decoded, which drops it.
                let by_the_model = parts.iter().any(|part| part.data["type"] == "step-start");
                let parts: Vec<Part> = parts.into_iter().filter_map(v1_part).collect();
                let error = step.error.map(Failure::from);
                let error = error.or_else(|| interrupted_subtask(step.finish.as_deref(), &parts));
                let step = Assistant {
                    turned_down_at: turned_down_at(&data, &parts),
                    imported_stop: None,
                    cut_off: false,
                    v1_end: Some(V1End::of(completed_at(&data))),
                    parts,
                    completed_at: completed_at(&data),
                    finish: step.finish,
                    error,
                };
                assistant(step, by_the_model)
            }
            Err(unknown) => unknown,
        },
        role => Body::Unknown {
            wire_type: role.map(str::to_owned),
            raw: data,
        },
    }
}

/// Error messages 1.x stores on a tool call the user rejected or dismissed.
const TURNED_DOWN_ERRORS: [&str; 2] = [
    "The user rejected permission to use this specific tool call.",
    "The user dismissed this question",
];

/// Error message 1.x stores on a `task` tool call cancelled when the instance was disposed of.
const CANCELLED_SUBTASK_ERROR: &str = "Cancelled";

/// When the last call of a step ended that failed because the user rejected its permission
/// request or dismissed its question, in the words of 1.x. A rejection with feedback has another
/// error, and opencode goes on after it. A step that hasn't ended has none.
fn turned_down_at(data: &Value, parts: &[Part]) -> Option<i64> {
    let completed = completed_at(data)?;
    // 2.x's import dates the step's end from when its row was last written, which can be long
    // after the call's, and a 2.x fork's copy of the step keeps that date. So the step's end only
    // stands in for a call that records none.
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Tool(Tool {
                state: ToolState::Failed(error),
                ended,
                ..
            }) if TURNED_DOWN_ERRORS.contains(&error.as_str()) => Some(ended.unwrap_or(completed)),
            _ => None,
        })
        .max()
}

/// The abort that 1.x leaves unrecorded on the step that runs a command's Subagent. Interrupted
/// during that call, as when its instance is disposed of, the step keeps `tool-calls` and no
/// error, and only the call says `Cancelled`. After a call with another error opencode goes on,
/// as it does when the Subagent is cancelled first.
fn interrupted_subtask(finish: Option<&str>, parts: &[Part]) -> Option<Failure> {
    let cancelled = parts.iter().any(|part| {
        matches!(
            part,
            Part::Tool(Tool { name, state: ToolState::Failed(error), .. })
                if name == "task" && error == CANCELLED_SUBTASK_ERROR
        )
    });
    (finish == Some("tool-calls") && cancelled).then(|| Failure {
        aborted: true,
        message: CANCELLED_SUBTASK_ERROR.to_owned(),
    })
}

fn v1_part(part: PartRow<Value>) -> Option<Part> {
    let PartRow {
        created,
        data: part,
    } = part;
    #[derive(Deserialize)]
    struct Call {
        tool: String,
        #[serde(rename = "callID")]
        call_id: String,
        state: State,
    }
    #[derive(Deserialize)]
    struct State {
        status: String,
        #[serde(default)]
        input: Value,
        output: Option<String>,
        error: Option<String>,
        #[serde(default)]
        metadata: Value,
        #[serde(default)]
        time: Value,
    }

    let unknown = |part: Value| Part::Unknown {
        wire_type: wire_type(&part),
        raw: part,
    };
    Some(match part["type"].as_str() {
        Some("text") => Part::Text(part["text"].as_str()?.to_owned()),
        Some("reasoning") => Part::Reasoning(part["text"].as_str()?.to_owned()),
        Some("tool") => match Call::deserialize(&part) {
            Ok(Call {
                tool,
                call_id,
                state,
            }) => Part::Tool(Tool {
                child: child(&tool, &state.metadata),
                started: state.time["start"].as_i64().or(Some(created)),
                ended: state.time["end"].as_i64(),
                name: tool,
                call_id,
                state: match state.status.as_str() {
                    "completed" => ToolState::Completed(state.output.unwrap_or_default()),
                    "error" => ToolState::Failed(state.error.unwrap_or_default()),
                    _ => ToolState::Open,
                },
                input: state.input,
            }),
            Err(_) => unknown(part),
        },
        // Known, with no event.
        Some(
            "agent" | "compaction" | "file" | "patch" | "retry" | "snapshot" | "step-finish"
            | "step-start" | "subtask",
        ) => return None,
        _ => unknown(part),
    })
}
