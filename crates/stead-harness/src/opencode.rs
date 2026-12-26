//! The read-only session reader over opencode's SQLite database, for Migration.
//!
//! [`OpencodeReader`] is created for opencode's data directory, which holds `opencode.db`:
//! `~/.local/share/opencode`, or a Harness profile's `$XDG_DATA_HOME/opencode`. It reads both
//! layouts that opencode has kept there, 1.x's `session`, `message` and `part` tables and 2.x's
//! `session_v2`, `session_message` and `session_part`. It was tested with 1.19.6 and 2.6.7.
//! A 2.x database last written by a version before 2.3 lacks a table and columns that the reader
//! queries, so reading it fails.
//!
//! - Anchors are message ids. All events from one message share its id.
//! - In 1.x, rejecting a permission request without a message, or dismissing a question, stops
//!   opencode. A step with a call that failed so counts as an answer, and its Turn ends as
//!   interrupted, also once 2.x has imported it. A prompt sent before that call ended stays in
//!   the Turn, as does one that nothing answers, sent before the step ended. A 2.x fork's copy
//!   of an imported step has no 1.x row to say when that was, so there such a prompt, if sent
//!   after the call ended, starts its own Turn. With `experimental.continue_loop_on_deny`,
//!   opencode makes another step instead, and the Turn goes on. The database doesn't record
//!   that setting, so a read made before the next step is stored tells the Turn as ended.
//! - In 1.x, a step that failed or was aborted stops opencode too. A prompt that nothing
//!   answers, sent before the step ended, stays in its Turn, also once 2.x has imported it. A
//!   2.x fork's copy of an imported step has no 1.x row, so there it starts its own Turn.
//! - A later run of 2.x's that adds no prompt or step, such as a manual compaction, leaves the
//!   Turn of an imported step that stopped opencode as it was.
//! - A stop while 1.x waits to retry a request leaves a step with neither a `finish` nor an
//!   error. Unless a compaction for a context overflow follows it, such a step stops opencode as
//!   a failed one does, and its Turn ends as interrupted. A stream that ends without a finish
//!   leaves one too, so a read made before the next step is stored tells the Turn as ended. A
//!   session that 2.x has imported reads the same, going by 1.x's rows. A 2.x fork's copy of the
//!   step has no 1.x row, so there the next prompt stays in its Turn, and one that only called
//!   `bash` reads as a command.
//! - In 1.x, a compaction that opencode starts itself is part of the Turn. Its summary step ends or
//!   holds open the Turn as another step would, with none of its text told; once a non-overflow
//!   automatic compaction writes its summary after an answer, it keeps the Turn open until the
//!   run's next step (or ends it as the answer did if opencode stopped writing). One that the user
//!   asked for opens no Turn. It ends one at its summary step if
//!   its run had not stopped (during or after a step that called a tool with none turned down, a
//!   compaction for an overflowed step that wrote its summary, or a non-overflow automatic
//!   compaction after an answer that wrote its summary), if the run took
//!   the request while an earlier compaction still ran, or if it leaves a prompt or report
//!   unanswered, as when a run does a stopped compaction again. A written summary completes a Turn
//!   whose run had not stopped and got no prompt or report once its step (or an earlier summary)
//!   ended, and otherwise leaves it interrupted. A summary step that wrote none ends the Turn as
//!   it ended. After an answer, a compaction that the user asked for leaves the Turn as the answer
//!   did, however the compaction ended.
//! - 2.x's import leaves out the summary step that answers a compaction's request. When opencode
//!   started the compaction and its summary step ended without writing a summary (after a step that
//!   overflowed the context, or one that called a tool and had none turned down), the step before
//!   it takes its end from 1.x's row of it, so the Turn reads the same, unless a prompt or report
//!   came after that step: an imported session then reads the summary step from 1.x's rows, so the
//!   run ends after that message as in 1.x. When opencode started one after an answer (with no call
//!   turned down and no later prompt, waking report, or manual compaction ending its run) and its
//!   summary step wrote no summary or wrote a non-overflow summary, an imported session reads the
//!   summary step from 1.x's rows so the Turn reads as in 1.x (ending as the answer did when the
//!   import is no longer writing it). When a later prompt or waking report runs an automatic compaction
//!   that wrote no summary, or a compaction that the user asked for, before its first step, an
//!   imported session reads the summary step from 1.x's rows too, so that Turn ends (or stays open
//!   if opencode died) as in 1.x. When the user asked for one during or after a step that called a
//!   tool (and had none turned down), a compaction after an overflowed step that wrote its
//!   summary, or a non-overflow automatic compaction after an answer that wrote its summary, or
//!   while a later compaction of its run ran, an imported session reads the summary
//!   step from 1.x's rows so the Turn ends (or stays open if opencode died) as in 1.x. Any 1.x
//!   `summary: true` step that 2.x kept (such as a redone compaction's) is read from 1.x's rows
//!   too, so none of its text or parts is told and a redone manual compaction ends its Turn as in
//!   1.x. Once 2.x has imported the session, an answer's Turn reads as the answer left it if the
//!   compaction after it wrote an overflow summary, wrote a non-overflow summary followed by
//!   nothing, followed a prompt or waking report sent after the answer ended, or was asked for by
//!   the user without also following a post-answer report after an in-step message.
//! - In 1.x, a prompt sent while the model writes its answer stays in that Turn, as the same run
//!   goes on to it, also once 2.x has imported it. If opencode dies first, the Turn ends after
//!   that prompt. A 2.x fork's copy of an imported step has no 1.x row, so there the prompt
//!   starts its own Turn. So it does if 1.x died before it recorded that the step ended, once a
//!   later step is stored: nothing then tells it from a prompt sent after opencode died.
//! - A step that opencode died in ends its Turn at the next prompt, unless 1.x wrote the step
//!   after that prompt, as a shell command that reports its output does, or a running `task`
//!   call's Subagent (or one nested under it) wrote messages belonging to that call after it: the
//!   prompt then came while opencode worked, and stays in the Turn. Rows that a fork, `opencode
//!   import` or pruning wrote again, a later `task` call continuing the same Subagent, and prompts
//!   sent directly to the Subagent don't show that, and nor do 2.x's, so there the prompt starts
//!   its own Turn.
//! - In 1.x, a command that runs a Subagent, such as `/review`, is stored as a message that
//!   holds only a `subtask` part. It is told with no user message, and otherwise counts as a
//!   prompt, so one sent after opencode stopped starts a new Turn.
//! - 2.x's import drops such a message, and the step that ran its Subagent. A session that 2.x
//!   imported gets both back from 1.x's rows, so it reads as above, unless a revert in 2.x has
//!   taken them back. A 2.x fork's copy of that history has no such rows: there the command's
//!   answer joins the Turn before it, and a command that was interrupted is not told.
//! - In 1.x, a background Subagent's report wakes the session that started it. One that comes
//!   after the model answered starts a new Turn, with no user message. One that comes during a
//!   step doesn't end the Turn, which ends as it would without the report. But a step that failed
//!   or was aborted ends opencode's run, so if the next step answers a report dated before such a
//!   step ended, that answer starts a new Turn. Sessions that 2.x has imported read the same,
//!   going by 1.x's rows for when each step ended. A 2.x fork's copies of imported steps have no
//!   such rows, so a report that came between a step's end and the last write of its row is read
//!   there as one that came during the step.
//! - A session's Subagents are sessions of their own. Reading one gives its conversation, with
//!   its session id as the scope. Reading the session that started it tells only that it started
//!   and finished, in the same scope. The finish has the anchor of the Subagent's message that
//!   ended it. As a Turn stays open, a Subagent whose last message isn't an answer isn't told as
//!   finished until something else shows that it is over, unless that message is a 1.x step that
//!   was cut off as above. It is then told as stopped:
//!   - The last tool call that named it waited for it, and either got its result or never will,
//!     because opencode died during the call and has since begun another step in that session. A
//!     call that left it running in the background doesn't count.
//!   - A prompt in a session above it came after its last message, while it isn't being written.
//!     Only its own session counts here, not the Subagents under it.
//! - While a Subagent's session can't be read, its finish is left out, and so is its start
//!   unless a tool call names it. A Subagent without messages is told only by such a call too.
//! - A revert, which opencode's `/undo` makes, can start at a prompt that was sent during another
//!   one's Turn. It is only made while nothing runs, so what it leaves of that Turn ends there, as
//!   its last step says and otherwise as interrupted. The database shows such a cut while the
//!   revert is only staged and, for messages that 2.x imported, by 1.x's rows, which a revert in
//!   2.x leaves alone. Once opencode has carried out one in a Turn of 2.x's own, or in 1.x, nothing
//!   tells it from a Turn that went on, so the next prompt joins what is left. So it does in a 2.x
//!   fork's copy of an imported Turn, which has no 1.x rows.
//! - A revert that opencode has staged but not carried out takes back the Subagents started from
//!   its message on: they are neither told nor listed.
//! - A fork holds copies of the original's messages under new ids. Reading it with the anchor
//!   of its [`ForkOrigin`] leaves the copies out. opencode 1.x records no forks.
//! - opencode doesn't say whether a program has a session open, so a session counts as being
//!   written when a Turn in it is unfinished and it changed in the last hour, or when a Subagent
//!   under it counts as being written.
//! - While 2.x is still bringing 1.x's sessions into its own tables, the rest are read from
//!   1.x's.
//!
//! Reading leaves the home as it was: no file in it is created or changed, and opencode is
//! never kept from writing. What is only in the database's write-ahead log is read too.

mod database;
mod events;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use self::database::{Database, Message, Session};
use self::events::{Record, SessionMessages};
use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use crate::time::Timestamp;

/// How long a session with an unfinished Turn counts as being written after it last changed.
const WRITING_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Reads the opencode sessions in one data directory. The module docs say how.
#[derive(Debug, Clone)]
pub struct OpencodeReader {
    home: PathBuf,
}

impl OpencodeReader {
    /// Creates a reader for the data directory that holds `opencode.db`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
}

impl SessionReader for OpencodeReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let found =
            database::with_database(&self.home, |database| read(database, session, after, now()))?;
        found.unwrap_or_else(|| Err(ReaderError::SessionNotFound(session.clone())))
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let found = database::with_database(&self.home, |database| discover(database, now()))?;
        found.unwrap_or_else(|| Ok(Vec::new()))
    }
}

fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

fn read(
    database: &Database,
    session: &NativeSessionId,
    after: Option<&Anchor>,
    now: i64,
) -> Result<Vec<SessionEvent>, ReaderError> {
    let sessions = database.sessions()?;
    let children = children(&sessions);
    let root = sessions
        .iter()
        .find(|found| found.id == session.as_str())
        .ok_or_else(|| ReaderError::SessionNotFound(session.clone()))?;

    let fork = fork_point(database, &sessions, root)?;
    let own = database.messages(root)?;
    let prompted = last_prompt(database, &sessions, root, &own)?;
    let own = SessionMessages {
        session: root,
        being_written: is_being_written(root, &own, now),
        messages: own,
        copied_through: fork.as_ref().map(|fork| fork.copied_seq),
    };
    let reverted_from = reverted_from(database, root)?;
    let mut subagents = Vec::new();
    for &child in children.get(root.id.as_str()).into_iter().flatten() {
        if is_taken_back(child, reverted_from) {
            continue;
        }
        // A flagged child is flagged itself, and the session that started it still reads.
        let messages = ok_unless_flagged(database.messages(child), Vec::new())?;
        subagents.push(SessionMessages {
            session: child,
            being_written: is_being_written(child, &messages, now),
            messages,
            copied_through: None,
        });
    }
    let nested = if root.is_v1 && root.parent_id.is_none() {
        nested_subagents(database, &children, root, &subagents)?
    } else {
        BTreeMap::new()
    };
    let mut records = events::records(&own, &subagents, &nested, prompted);

    if let Some(anchor) = after {
        let lost = || ReaderError::AnchorNotFound(anchor.clone());
        if anchor.kind != AnchorKind::OpencodeMessageId {
            return Err(lost());
        }
        let position = records
            .iter()
            .rposition(|record| record.message_id == anchor.value);
        if let Some(position) = position {
            records.drain(..=position);
        } else {
            let fork = fork
                .filter(|fork| fork.at.as_ref() == Some(anchor))
                .ok_or_else(lost)?;
            records.retain(|record| record.session_id != root.id || record.seq > fork.copied_seq);
        }
    }
    Ok(records
        .into_iter()
        .flat_map(|Record { events, .. }| events)
        .collect())
}

fn ok_unless_flagged<T>(result: Result<T, ReaderError>, fallback: T) -> Result<T, ReaderError> {
    match result {
        Ok(value) => Ok(value),
        Err(ReaderError::Flagged(_)) => Ok(fallback),
        Err(error) => Err(error),
    }
}

/// Loads the 1.x Subagents nested under `direct` (grandchildren and deeper), skipping any taken
/// back by a staged revert on their parent and any that fail to decode.
fn nested_subagents<'a>(
    database: &Database,
    children: &BTreeMap<&'a str, Vec<&'a Session>>,
    root: &'a Session,
    direct: &[SessionMessages<'a>],
) -> Result<BTreeMap<&'a str, Vec<Message>>, ReaderError> {
    let mut nested = BTreeMap::new();
    let mut pending: Vec<&'a Session> = direct
        .iter()
        .filter(|child| child.session.is_v1 && !child.messages.is_empty())
        .map(|child| child.session)
        .collect();
    let mut seen: BTreeSet<&'a str> = std::iter::once(root.id.as_str())
        .chain(direct.iter().map(|child| child.session.id.as_str()))
        .collect();
    while let Some(parent) = pending.pop() {
        // A flagged parent or child is flagged itself, and the session above it still reads.
        let reverted_from = ok_unless_flagged(reverted_from(database, parent), None)?;
        for &child in children.get(parent.id.as_str()).into_iter().flatten() {
            if !child.is_v1
                || is_taken_back(child, reverted_from)
                || !seen.insert(child.id.as_str())
            {
                continue;
            }
            let messages = ok_unless_flagged(database.messages(child), Vec::new())?;
            if !messages.is_empty() {
                pending.push(child);
            }
            nested.insert(child.id.as_str(), messages);
        }
    }
    Ok(nested)
}

/// Each session's Subagent sessions.
fn children(sessions: &[Session]) -> BTreeMap<&str, Vec<&Session>> {
    let mut children: BTreeMap<&str, Vec<&Session>> = BTreeMap::new();
    for session in sessions {
        if let Some(parent) = &session.parent_id {
            children.entry(parent).or_default().push(session);
        }
    }
    children
}

/// When the message of a session's staged revert was made. The revert takes back the Subagents
/// started from then on.
fn reverted_from(database: &Database, session: &Session) -> Result<Option<i64>, ReaderError> {
    match &session.revert {
        Some(message) => database.created(session, message),
        None => Ok(None),
    }
}

/// When the last prompt was sent in `session`, whose messages are `own`, or in one above it.
fn last_prompt(
    database: &Database,
    sessions: &[Session],
    session: &Session,
    own: &[Message],
) -> Result<Option<i64>, ReaderError> {
    let mut latest = events::last_prompt(own);
    let mut seen = BTreeSet::from([session.id.as_str()]);
    let mut above = session.parent_id.as_deref();
    while let Some(id) = above.filter(|id| seen.insert(*id))
        && let Some(parent) = sessions.iter().find(|found| found.id == id)
    {
        match database.messages(parent) {
            Ok(messages) => latest = latest.max(events::last_prompt(&messages)),
            // It is flagged itself, and the sessions under it still read.
            Err(ReaderError::Flagged(_)) => {}
            Err(error) => return Err(error),
        }
        above = parent.parent_id.as_deref();
    }
    Ok(latest)
}

fn is_taken_back(child: &Session, reverted_from: Option<i64>) -> bool {
    reverted_from.is_some_and(|from| child.created >= from)
}

/// The Subagent sessions that staged reverts took back, with those under them.
fn taken_back<'a>(
    database: &Database,
    sessions: &'a [Session],
) -> Result<BTreeSet<&'a str>, ReaderError> {
    let children = children(sessions);
    let children_of = |parent: &str| children.get(parent).into_iter().flatten().copied();
    let mut pending = Vec::new();
    for session in sessions {
        let from = match reverted_from(database, session) {
            Ok(from) => from,
            // The session is flagged itself, and the others are still listed.
            Err(ReaderError::Flagged(_)) => None,
            Err(error) => return Err(error),
        };
        pending.extend(children_of(&session.id).filter(|child| is_taken_back(child, from)));
    }
    let mut taken = BTreeSet::new();
    while let Some(session) = pending.pop() {
        if taken.insert(session.id.as_str()) {
            pending.extend(children_of(&session.id));
        }
    }
    Ok(taken)
}

/// Where a fork left the session it came from.
struct ForkPoint {
    /// The place its copies end at or before. Its own messages come after.
    copied_seq: i64,
    /// The original's last message that has events and that the fork holds a copy of.
    at: Option<Anchor>,
}

fn fork_point(
    database: &Database,
    sessions: &[Session],
    session: &Session,
) -> Result<Option<ForkPoint>, ReaderError> {
    let Some(fork) = &session.fork else {
        return Ok(None);
    };
    let Some(original) = sessions.iter().find(|found| found.id == fork.session_id) else {
        return Ok(None);
    };
    let Some(boundary) = database.seq(&fork.session_id, &fork.message_id)? else {
        return Ok(None);
    };
    let copied_seq = boundary - i64::from(fork.before);
    let messages = match database.messages(original) {
        Ok(messages) => messages,
        // The original is flagged itself, and the fork's own messages still read.
        Err(ReaderError::Flagged(_)) => Vec::new(),
        Err(error) => return Err(error),
    };
    let original = SessionMessages {
        session: original,
        messages,
        being_written: false,
        copied_through: None,
    };
    let told = events::records(&original, &[], &BTreeMap::new(), None);
    // opencode leaves what is still running out of a fork, even at its boundary. A copy keeps
    // its message's place.
    let copied = database.seqs_through(&session.id, copied_seq)?;
    let at = told
        .iter()
        .rfind(|record| copied.contains(&record.seq) && !record.events.is_empty())
        .map(|record| Anchor::opencode_message_id(&record.message_id));
    Ok(Some(ForkPoint { copied_seq, at }))
}

fn last_write(session: &Session, messages: &[Message]) -> i64 {
    messages
        .iter()
        .map(|message| message.updated)
        .fold(session.updated, i64::max)
}

fn is_being_written(session: &Session, messages: &[Message], now: i64) -> bool {
    // An unset time sorts before every set one. 1.x only stages a revert while nothing runs.
    let unfinished = session.running_since > session.idle_since
        || (session.is_v1 && session.revert.is_none() && events::awaits_more(messages));
    let changed = last_write(session, messages).max(session.running_since.unwrap_or_default());
    unfinished && now.saturating_sub(changed) < WRITING_WINDOW_MS
}

/// What discovery learns from a session's own messages.
#[derive(Default)]
struct Summary {
    updated: i64,
    being_written: bool,
    flagged: Option<FlagReason>,
}

fn discover(database: &Database, now: i64) -> Result<Vec<DiscoveredSession>, ReaderError> {
    let sessions = database.sessions()?;
    let taken_back = taken_back(database, &sessions)?;
    let listed: Vec<&Session> = sessions
        .iter()
        .filter(|session| !taken_back.contains(session.id.as_str()))
        .collect();
    let mut summaries: BTreeMap<&str, Summary> = BTreeMap::new();
    for &session in &listed {
        let summary = match database.messages(session) {
            Ok(messages) => Summary {
                updated: last_write(session, &messages),
                being_written: is_being_written(session, &messages, now),
                flagged: None,
            },
            Err(ReaderError::Flagged(reason)) => Summary {
                updated: session.updated,
                being_written: false,
                flagged: Some(reason),
            },
            Err(error) => return Err(error),
        };
        summaries.insert(&session.id, summary);
    }
    // While a Subagent runs, opencode is still working for the sessions above it, and their
    // reads have yet to tell that it finished.
    let parents: BTreeMap<&str, &str> = listed
        .iter()
        .filter_map(|session| Some((session.id.as_str(), session.parent_id.as_deref()?)))
        .collect();
    for &session in &listed {
        let being_written = summaries[session.id.as_str()].being_written;
        let mut seen = BTreeSet::from([session.id.as_str()]);
        let mut id = session.id.as_str();
        while let Some(&parent) = parents.get(id) {
            let Some(summary) = summaries.get_mut(parent).filter(|_| seen.insert(parent)) else {
                break;
            };
            summary.being_written |= being_written;
            id = parent;
        }
    }

    listed
        .into_iter()
        .map(|session| {
            let summary = &summaries[session.id.as_str()];
            let mut found = DiscoveredSession::new(NativeSessionId::new(&session.id));
            found.cwd = session.directory.as_ref().map(PathBuf::from);
            found.title = session.title.clone();
            found.created_at = Some(Timestamp::from_unix_millis(session.created));
            found.updated_at = Some(Timestamp::from_unix_millis(summary.updated));
            found.parent = session.parent_id.as_ref().map(|parent| ParentLink {
                session_id: NativeSessionId::new(parent),
                subagent: Some(SubagentScope::new(&session.id)),
            });
            if let Some(fork) = &session.fork {
                found.fork = Some(ForkOrigin {
                    session_id: NativeSessionId::new(&fork.session_id),
                    at: fork_point(database, &sessions, session)?.and_then(|point| point.at),
                });
            }
            found.being_written = summary.being_written;
            found.flagged = summary.flagged.clone();
            Ok(found)
        })
        .collect()
}
